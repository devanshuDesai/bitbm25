//! Aggregates in the index (spec "SQL surface pushed down"; plan Task 13): which `GROUP BY` keys
//! and aggregates the aggregate scan computes, the plan it carries (`AggScan`), its cost, and the
//! finalization of the engine's states into Postgres's values. The scan node is `count.rs`.
//!
//! The scan's tuple is its keys and its distinct `Aggref`s (ruling A1): Postgres evaluates every
//! target expression over them above the scan, and `HAVING` is the scan's own qual.

use std::io;

use bitbm25::{Agg, AggState, BigSum, CmpOp, ColumnKind, ColumnSpec, GroupKey, IntWidth, SortKey, Sum, TruncUnit, Value};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use crate::descriptor::Descriptor;
use crate::diag::{raise_engine, Diag, EngineAt};
use crate::scan::plan::Private;
use crate::scan::pred::{btree_cmp, covered_column, deparse, deterministic, is_c_collation, strip, Col, PlanPred, Rule, Tree};
use crate::scan::Elements;

/// Whether the aggregate scan may be planned (`bitbm25.enable_aggregate_scan`).
pub(crate) fn enabled() -> bool {
    crate::facet::ENABLE_AGGREGATE_SCAN.get()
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

/// An aggregate: the engine's (its FILTER, a tree over the scan's leaves and values, made the
/// engine's `Filtered` at execution), how its state becomes Postgres's value, Postgres's result
/// type, and its input's type (InvalidOid for `count(*)`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AggPlan {
    pub(crate) agg: Agg,
    pub(crate) fin: Fin,
    pub(crate) filter: Option<PlanPred>,
    pub(crate) result: pg_sys::Oid,
    pub(crate) input: pg_sys::Oid,
}

#[derive(Clone, Debug, PartialEq)]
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
    /// The aggregate's own deserializer and final function over the moments' state (A9).
    Moments { deserial: pg_sys::Oid, finalfn: pg_sys::Oid },
    /// The fraction argument (None: NULL) with its elements (None: a NULL element).
    Percentile { cont: bool, array: bool, fractions: Option<Vec<Option<f64>>> },
    ArrayAgg,
    StringAgg { delimiter: String },
    /// `bitbm25.facet`'s buckets through `facet::render`; `top` as given (None: NULL or omitted;
    /// a negative one raises for a group with rows, M11).
    Facet { top: Option<i32> },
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

fn sort_out(o: &mut Vec<u8>, k: &SortKey) {
    match k {
        SortKey::Score => o.push(0),
        SortKey::Column { col, desc, nulls_first } => {
            o.push(1);
            o.extend_from_slice(&col.to_le_bytes());
            o.extend_from_slice(&[*desc as u8, *nulls_first as u8]);
        }
    }
}

fn fin_out(o: &mut Vec<u8>, f: &Fin) {
    match f {
        Fin::Moments { deserial, finalfn } => {
            o.push(11);
            o.extend_from_slice(&deserial.to_u32().to_le_bytes());
            o.extend_from_slice(&finalfn.to_u32().to_le_bytes());
        }
        Fin::Percentile { cont, array, fractions } => {
            o.extend_from_slice(&[12, *cont as u8, *array as u8, fractions.is_some() as u8]);
            let fractions = fractions.as_deref().unwrap_or_default();
            o.extend_from_slice(&(fractions.len() as u32).to_le_bytes());
            for p in fractions {
                o.push(p.is_some() as u8);
                o.extend_from_slice(&p.unwrap_or(0.0).to_bits().to_le_bytes());
            }
        }
        Fin::ArrayAgg => o.push(13),
        Fin::StringAgg { delimiter } => {
            o.push(14);
            o.extend_from_slice(&(delimiter.len() as u32).to_le_bytes());
            o.extend_from_slice(delimiter.as_bytes());
        }
        Fin::Facet { top } => {
            o.extend_from_slice(&[15, top.is_some() as u8]);
            o.extend_from_slice(&top.unwrap_or(0).to_le_bytes());
        }
        f => o.push(FINS.iter().position(|x| x == f).expect("a fin without data") as u8),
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
        Agg::Moments(c) => (11, Some(c)),
        Agg::Percentile { col, .. } => (12, Some(col)),
        Agg::Collect { col, .. } => (13, Some(col)),
        Agg::Facet(c) => (14, Some(c)),
        a => unreachable!("an aggregate recognition never makes: {a:?}"),
    };
    o.push(tag);
    if let Some(c) = col {
        o.extend_from_slice(&c.to_le_bytes());
    }
    match a {
        Agg::Percentile { fractions, cont, .. } => {
            o.push(*cont as u8);
            o.extend_from_slice(&(fractions.len() as u32).to_le_bytes());
            fractions.iter().for_each(|p| o.extend_from_slice(&p.to_bits().to_le_bytes()));
        }
        Agg::Collect { order, limit, .. } => {
            o.extend_from_slice(&(order.len() as u16).to_le_bytes());
            order.iter().for_each(|k| sort_out(o, k));
            o.push(limit.is_some() as u8);
            o.extend_from_slice(&(limit.unwrap_or(0) as u64).to_le_bytes());
        }
        _ => {}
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
    fn oid(&mut self) -> pg_sys::Oid {
        pg_sys::Oid::from(self.u32())
    }
}

fn key_in(r: &mut R, desc: &Descriptor) -> GroupKey {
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
            let inner = key_in(r, desc);
            // a column's constant is of its kind (a wide numeric at its column's scale: B2)
            fn column(k: &GroupKey) -> Option<u16> {
                match k {
                    GroupKey::Column(c) => Some(*c),
                    GroupKey::Coalesce(k, _) => column(k),
                    _ => None,
                }
            }
            let kind = column(&inner).and_then(|c| desc.base.columns.get(c as usize)).map(|c| &c.kind);
            GroupKey::Coalesce(Box::new(inner), crate::row::value_in(&mut r.0, 0, kind).expect("a constant this encoding wrote"))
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
        10 => Agg::BoolOr(r.u16()),
        11 => Agg::Moments(r.u16()),
        12 => {
            let (col, cont, n) = (r.u16(), r.u8() != 0, r.u32());
            Agg::Percentile { col, cont, fractions: (0..n).map(|_| r.f64()).collect() }
        }
        14 => Agg::Facet(r.u16()),
        _ => {
            let col = r.u16();
            let order = (0..r.u16()).map(|_| if r.u8() == 0 { SortKey::Score } else { SortKey::Column { col: r.u16(), desc: r.u8() != 0, nulls_first: r.u8() != 0 } }).collect();
            let (has, n) = (r.u8() != 0, r.i64() as usize);
            Agg::Collect { col, order, limit: has.then_some(n) }
        }
    }
}

fn fin_in(r: &mut R) -> Fin {
    match r.u8() {
        11 => Fin::Moments { deserial: r.oid(), finalfn: r.oid() },
        12 => {
            let (cont, array, has) = (r.u8() != 0, r.u8() != 0, r.u8() != 0);
            let fractions: Vec<Option<f64>> = (0..r.u32()).map(|_| (r.u8() != 0, r.f64())).map(|(s, p)| s.then_some(p)).collect();
            Fin::Percentile { cont, array, fractions: has.then_some(fractions) }
        }
        13 => Fin::ArrayAgg,
        14 => {
            let n = r.u32() as usize;
            Fin::StringAgg { delimiter: String::from_utf8_lossy(r.take(n)).into_owned() }
        }
        15 => {
            let has = r.u8() != 0;
            let top = r.u32() as i32;
            Fin::Facet { top: has.then_some(top) }
        }
        t => FINS[t as usize].clone(),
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
                    fin_out(&mut o, &a.fin);
                    o.extend_from_slice(&a.result.to_u32().to_le_bytes());
                    o.extend_from_slice(&a.input.to_u32().to_le_bytes());
                    // a FILTER as a tree's encoding (its leaves and values are the scan's)
                    let f = a.filter.as_ref().map(|p| Tree { pred: p.clone(), leaves: Vec::new(), residuals: Vec::new(), implied: Vec::new() }.encode()).unwrap_or_default();
                    o.push(a.filter.is_some() as u8);
                    o.extend_from_slice(&(f.len() as u32).to_le_bytes());
                    o.extend_from_slice(&f);
                }
            }
        }
        o
    }

    /// The plan `encode` wrote, for the index of descriptor `desc`.
    pub(crate) fn decode(b: &[u8], desc: &Descriptor) -> AggScan {
        let mut r = R(b);
        let items = (0..r.u16())
            .map(|_| match r.u8() {
                0 => Item::Key(KeyPlan { key: key_in(&mut r, desc), ty: pg_sys::Oid::from(r.u32()), typmod: r.u32() as i32 }),
                _ => {
                    let (agg, fin, result, input, has) = (agg_in(&mut r), fin_in(&mut r), r.oid(), r.oid(), r.u8() != 0);
                    let n = r.u32() as usize;
                    let filter = has.then(|| Tree::decode(r.take(n)).pred);
                    Item::Agg(AggPlan { agg, fin, filter, result, input })
                }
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
    unsafe { PgList::<pg_sys::Node>::from_pg(l).ptrs().collect() }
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
    columns: Vec<ColumnSpec>,
    /// The binding keys of the `bitbm25.score` calls bound to the row scan (plan.rs's `bind_scores`).
    scores: Vec<i64>,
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
    /// column cast to float8 (`i2tod`, `i4tod`, `i8tod`, `ftod`; never `numeric_float8`, B4);
    /// `percentile_cont`'s also a numeric column through `numeric_float8` (`numeric`).
    unsafe fn float_operand(&self, n: *mut pg_sys::Node, whole: *mut pg_sys::Node, rule: Rule, numeric: bool) -> Result<Col, NotPushed> {
        // SAFETY: as above.
        unsafe {
            let no = || self.no(rule, whole);
            match func(n) {
                Some((pg_sys::F_FLOAT8_INT2 | pg_sys::F_FLOAT8_INT4 | pg_sys::F_FLOAT8_INT8, a)) if a.len() == 1 => {
                    let c = self.column(a[0], whole, rule)?;
                    if c.kind == ColumnKind::Int { Ok(c) } else { Err(no()) }
                }
                Some((pg_sys::F_FLOAT8_NUMERIC, a)) if a.len() == 1 && numeric => {
                    let c = self.column(a[0], whole, rule)?;
                    if matches!(c.kind, ColumnKind::Numeric { .. } | ColumnKind::NumericAny) { Ok(c) } else { Err(no()) }
                }
                Some((pg_sys::F_FLOAT8_FLOAT4, a)) if a.len() == 1 => self.column(a[0], whole, rule),
                Some(_) => Err(no()),
                None if pg_sys::exprType(n) == pg_sys::FLOAT8OID => self.column(n, whole, rule),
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
                Some((pg_sys::F_FLOAT8MI, x, o)) => Ok((self.float_operand(x, whole, Rule::GroupKeyUnsupported, false)?, Some(const_f64(o).ok_or_else(no)?), i)),
                _ => Ok((self.float_operand(num, whole, Rule::GroupKeyUnsupported, false)?, None, i)),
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
                        let c = self.float_operand(a[0], whole, Rule::GroupKeyUnsupported, false)?;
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

    /// The aggregate plan of `a` (its FILTER apart: `filter`), and its argument (None for
    /// `count(*)`).
    unsafe fn agg_plan(&self, a: *mut pg_sys::Aggref) -> Result<(AggPlan, Option<*mut pg_sys::Node>), NotPushed> {
        // SAFETY: an Aggref of the statement.
        unsafe {
            use bitbm25::{Agg, ColumnKind, Value};
            use pg_sys::*;
            let whole = a.cast::<Node>();
            let no = |rule| self.no(rule, whole);
            let f = (*a).aggfnoid.to_u32();
            let distinct = !(*a).aggdistinct.is_null();
            let result = (*a).aggtype;
            let percentile = match f {
                F_PERCENTILE_CONT_FLOAT8_FLOAT8 => Some((true, false)),
                F_PERCENTILE_CONT__FLOAT8_FLOAT8 => Some((true, true)),
                F_PERCENTILE_DISC_FLOAT8_ANYELEMENT => Some((false, false)),
                F_PERCENTILE_DISC__FLOAT8_ANYELEMENT => Some((false, true)),
                _ => None,
            };
            let collect = matches!(f, F_ARRAY_AGG_ANYNONARRAY | F_STRING_AGG_TEXT_TEXT);
            let facet = crate::scan::facet_functions().contains(&Some((*a).aggfnoid));
            let kind = if percentile.is_some() { AGGKIND_ORDERED_SET } else { AGGKIND_NORMAL };
            // (an ORDER BY only where the order is the result's; no DISTINCT for those)
            if (*a).aggkind != kind as std::ffi::c_char
                || (*a).agglevelsup != 0
                || (!(*a).aggorder.is_null() && percentile.is_none() && !collect)
                || (!(*a).aggdirectargs.is_null() && percentile.is_none())
                || (distinct && (collect || facet || percentile.is_some()))
            {
                return Err(no(Rule::AggregateUnsupported));
            }
            if f == F_COUNT_ && (*a).aggstar {
                return Ok((AggPlan { agg: Agg::Count(None), fin: Fin::Rows, filter: None, result, input: InvalidOid }, None));
            }
            // the inputs (an ORDER BY's own expressions are resjunk entries after them)
            let inputs: Vec<*mut Node> = PgList::<TargetEntry>::from_pg((*a).args).ptrs().filter(|&t| !(*t).resjunk).map(|t| (*t).expr.cast()).collect();
            let sorts: Vec<*mut SortGroupClause> = PgList::<SortGroupClause>::from_pg((*a).aggorder).ptrs().collect();
            let Some((&arg, rest)) = inputs.split_first() else { return Err(no(Rule::AggregateUnsupported)) };
            let input = exprType(arg);
            let fits = |agg: &Agg, c: &Col| if bitbm25::agg_fits(agg, &self.columns[c.col as usize]) { Ok(()) } else { Err(no(Rule::AggregateUnsupported)) };
            let done = |agg: Agg, fin: Fin| Ok((AggPlan { agg, fin, filter: None, result, input }, Some(arg)));
            if let Some((cont, array)) = percentile {
                // ascending (the type's `<`; NULLs are left out wherever they sort)
                let ([sort], []) = (&sorts[..], rest) else { return Err(no(Rule::AggregateUnsupported)) };
                if btree_cmp((**sort).sortop, input) != Some(CmpOp::Lt) {
                    return Err(no(Rule::AggregateUnsupported));
                }
                let c = if cont { self.float_operand(arg, whole, Rule::AggregateUnsupported, true)? } else { self.column(arg, whole, Rule::AggregateUnsupported)? };
                if c.kind == ColumnKind::Keyword && !is_c_collation(exprCollation(arg)) {
                    return Err(no(Rule::KeywordOrderNeedsCCollation));
                }
                fits(&Agg::Percentile { col: c.col, fractions: Vec::new(), cont }, &c)?;
                // the fractions: a Const (A3), an array one-dimensional from 1 (M2)
                let [d] = args((*a).aggdirectargs)[..] else { return Err(no(Rule::AggregateUnsupported)) };
                let d = strip(d);
                if tag(d) != NodeTag::T_Const {
                    return Err(no(Rule::AggregateUnsupported));
                }
                let k = d.cast::<Const>();
                let fractions = if (*k).constisnull {
                    None
                } else if array {
                    let Some((vs, true)) = crate::row::array_values((*k).constvalue, &ColumnKind::Float) else { return Err(no(Rule::AggregateUnsupported)) };
                    Some(vs.iter().map(|v| if let Value::Float(p) = v { Some(*p) } else { None }).collect())
                } else {
                    Some(vec![Some(f64::from_bits((*k).constvalue.value() as u64))])
                };
                // the engine computes in-range fractions; for a NULL argument (NULL in every group) or
                // one out of range (raised by `finalize` as Postgres's final function raises it) only
                // the count is needed, and of `cont` over a numeric the cast of every input too,
                // which Postgres makes before (it may raise: 1e400 past float8; an int's or a
                // float's can't)
                let given: Vec<f64> = fractions.iter().flatten().flatten().copied().collect();
                let agg = if !given.is_empty() && given.iter().all(|p| (0.0..=1.0).contains(p)) {
                    Agg::Percentile { col: c.col, fractions: given, cont }
                } else if cont && matches!(c.kind, ColumnKind::Numeric { .. } | ColumnKind::NumericAny) {
                    Agg::Percentile { col: c.col, fractions: vec![0.5], cont }
                } else {
                    Agg::Count(Some(c.col))
                };
                return done(agg, Fin::Percentile { cont, array, fractions });
            }
            if facet {
                // bitbm25.facet(col[, top]): a type the SQL aggregate counts (keywords by bytes,
                // whatever the collation), `top` a Const (A3)
                let top = match rest {
                    [] => None,
                    [t] if tag(strip(*t)) == NodeTag::T_Const => {
                        let k = strip(*t).cast::<Const>();
                        (!(*k).constisnull).then(|| (*k).constvalue.value() as i32)
                    }
                    _ => return Err(no(Rule::AggregateUnsupported)),
                };
                if crate::facet::input_kind(input).is_none() {
                    return Err(no(Rule::AggregateUnsupported));
                }
                let c = self.column(arg, whole, Rule::AggregateUnsupported)?;
                let agg = Agg::Facet(c.col);
                fits(&agg, &c)?;
                return done(agg, Fin::Facet { top });
            }
            if collect {
                let c = self.column(arg, whole, Rule::AggregateUnsupported)?;
                let fin = match rest {
                    // string_agg(keyword, delimiter): the delimiter a non-NULL Const (A3)
                    [delim] if f == F_STRING_AGG_TEXT_TEXT && c.kind == ColumnKind::Keyword && !c.multi => match constant(*delim) {
                        Some(k) => Fin::StringAgg { delimiter: <&str as FromDatum>::from_polymorphic_datum((*k).constvalue, false, TEXTOID).unwrap_or("").to_owned() },
                        None => return Err(no(Rule::AggregateUnsupported)),
                    },
                    // array_agg of a scalar (of an array it's another function, M13)
                    [] if f == F_ARRAY_AGG_ANYNONARRAY && !c.multi => Fin::ArrayAgg,
                    _ => return Err(no(Rule::AggregateUnsupported)),
                };
                let agg = Agg::Collect { col: c.col, order: self.collect_order(a, &sorts, whole)?, limit: None };
                fits(&agg, &c)?;
                return done(agg, fin);
            }
            let moments = matches!(
                f,
                F_STDDEV_INT2 | F_STDDEV_INT4 | F_STDDEV_INT8 | F_STDDEV_NUMERIC | F_STDDEV_SAMP_INT2 | F_STDDEV_SAMP_INT4 | F_STDDEV_SAMP_INT8 | F_STDDEV_SAMP_NUMERIC
                    | F_STDDEV_POP_INT2 | F_STDDEV_POP_INT4 | F_STDDEV_POP_INT8 | F_STDDEV_POP_NUMERIC | F_VARIANCE_INT2 | F_VARIANCE_INT4 | F_VARIANCE_INT8
                    | F_VARIANCE_NUMERIC | F_VAR_SAMP_INT2 | F_VAR_SAMP_INT4 | F_VAR_SAMP_INT8 | F_VAR_SAMP_NUMERIC | F_VAR_POP_INT2 | F_VAR_POP_INT4
                    | F_VAR_POP_INT8 | F_VAR_POP_NUMERIC
            );
            if !rest.is_empty() {
                return Err(no(Rule::AggregateUnsupported));
            }
            if moments {
                let c = self.column(arg, whole, Rule::AggregateUnsupported)?;
                // the state's format is its deserializer's (numeric_poly_*: int2, int4; numeric_*:
                // int8, numeric)
                let (deserial, finalfn) = aggregate_functions((*a).aggfnoid);
                if distinct || !matches!(deserial.to_u32(), F_NUMERIC_POLY_DESERIALIZE | F_NUMERIC_DESERIALIZE) {
                    return Err(no(Rule::AggregateUnsupported));
                }
                let agg = Agg::Moments(c.col);
                fits(&agg, &c)?;
                return done(agg, Fin::Moments { deserial, finalfn });
            }
            let Some(fin) = fin_of(f, distinct) else { return Err(no(Rule::AggregateUnsupported)) };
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
                _ => unreachable!("fin_of gives part A's finalizations"),
            };
            fits(&agg, &c)?;
            done(agg, fin)
        }
    }

    /// A collect's order (array_agg's, string_agg's `ORDER BY`): covered scalar columns in their
    /// type's btree order (keywords under C or POSIX), and this scan's bound score descending.
    unsafe fn collect_order(&self, a: *mut pg_sys::Aggref, sorts: &[*mut pg_sys::SortGroupClause], whole: *mut pg_sys::Node) -> Result<Vec<SortKey>, NotPushed> {
        // SAFETY: the Aggref's sort clauses and target entries.
        unsafe {
            let no = |rule| self.no(rule, whole);
            sorts
                .iter()
                .map(|&s| {
                    let e = pg_sys::get_sortgroupclause_expr(s, (*a).args).cast::<pg_sys::Node>();
                    let cmp = btree_cmp((*s).sortop, pg_sys::exprType(e));
                    if crate::scan::plan::is_score_of(e, self.rel) {
                        // `bitbm25.score_bound(ctid, K)` of this scan, best first
                        let f = e.cast::<pg_sys::FuncExpr>();
                        let k = PgList::<pg_sys::Node>::from_pg((*f).args).at(1).and_then(|k| const_int(k));
                        let bound = Some((*f).funcid) == crate::scan::score_bound_function() && k.is_some_and(|k| self.scores.contains(&k));
                        return if bound && cmp == Some(CmpOp::Gt) { Ok(SortKey::Score) } else { Err(no(Rule::AggregateUnsupported)) };
                    }
                    let c = self.column(e, whole, Rule::AggregateUnsupported)?;
                    if c.multi || matches!(c.kind, ColumnKind::Range(_)) {
                        return Err(no(Rule::AggregateUnsupported));
                    }
                    if c.kind == ColumnKind::Keyword && !is_c_collation(pg_sys::exprCollation(e)) {
                        return Err(no(Rule::KeywordOrderNeedsCCollation));
                    }
                    let desc = match cmp {
                        Some(CmpOp::Lt) => false,
                        Some(CmpOp::Gt) => true,
                        _ => return Err(no(Rule::NonDefaultOperator)),
                    };
                    Ok(SortKey::Column { col: c.col, desc, nulls_first: (*s).nulls_first })
                })
                .collect()
        }
    }

    /// `a`'s FILTER as a tree over the scan's leaves and values (`tree`, `exprs`: its own appended),
    /// passing the scan tree's guards (B3): no residual, no typed jsonb filter, every value whose
    /// conversion can fail a `Const` that converts.
    unsafe fn filter(&self, a: *mut pg_sys::Aggref, tree: &mut Tree, exprs: &mut Vec<*mut pg_sys::Node>) -> Result<PlanPred, NotPushed> {
        // SAFETY: the Aggref's FILTER, a planner expression of the rel.
        unsafe {
            let clause = (*a).aggfilter.cast::<pg_sys::Node>();
            let ops = crate::scan::match_operators().unwrap_or(crate::scan::MatchOps([pg_sys::InvalidOid; 2]));
            let p = crate::scan::pred::build_filter(self.root, self.rel, self.index, self.desc, ops, clause, tree, exprs).map_err(|rule| self.no(rule, clause))?;
            if p.has_json_typed_filter() {
                return Err(NotPushed { rule: Rule::AggregateUnsupported, what: "typed jsonb sub-column".into() });
            }
            if !exact_filters(&p, (*self.index).indexoid, exprs) {
                return Err(self.no(Rule::NumericConstantNotAtScale, clause));
            }
            Ok(p)
        }
    }
}

/// Aggregate `f`'s deserialization and final functions (`pg_aggregate`, through its syscache).
unsafe fn aggregate_functions(f: pg_sys::Oid) -> (pg_sys::Oid, pg_sys::Oid) {
    // SAFETY: a syscache lookup, released below.
    unsafe {
        let t = pg_sys::SearchSysCache1(pg_sys::SysCacheIdentifier::AGGFNOID as i32, pg_sys::Datum::from(f));
        if t.is_null() {
            return (pg_sys::InvalidOid, pg_sys::InvalidOid);
        }
        let h = (*t).t_data;
        let form = h.cast::<u8>().add((*h).t_hoff as usize).cast::<pg_sys::FormData_pg_aggregate>();
        let fns = ((*form).aggdeserialfn, (*form).aggfinalfn);
        pg_sys::ReleaseSysCache(t);
        fns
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
/// column (a numeric only at the column's display scale, M4, an array's every element too; an
/// array of the stored shape), the key expression's otherwise. None when it can't be represented
/// exactly. (The CoalesceExpr has no typmod: Postgres shows the constant as written.)
unsafe fn coalesce_value(k: &GroupKey, col: &Col, c: *mut pg_sys::Const) -> Option<Value<'static>> {
    // SAFETY: a non-NULL Const of the key's type.
    unsafe {
        let (d, t) = ((*c).constvalue, (*c).consttype);
        match k {
            GroupKey::Column(_) => {
                if let ColumnKind::Numeric { scale } = col.kind {
                    let at_scale = |n: pgrx::AnyNumeric| {
                        let text = n.to_string(); // numeric_out's
                        matches!(text.as_str(), "NaN" | "Infinity" | "-Infinity") || text.split_once('.').map_or(0, |(_, f)| f.len()) == scale.max(0) as usize
                    };
                    let exact = if col.multi { pgrx::Array::<pgrx::AnyNumeric>::from_polymorphic_datum(d, false, t)?.iter().flatten().all(at_scale) } else { at_scale(pgrx::AnyNumeric::from_polymorphic_datum(d, false, t)?) };
                    if !exact {
                        return None;
                    }
                }
                if col.multi {
                    crate::row::array_values(d, &col.kind).filter(|v| v.1).map(|v| Value::Multi(v.0.into()))
                } else {
                    crate::row::value_exact(d, t, &col.kind)
                }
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

/// `[1:n]` with constants (`n` ≥ 1): n.
unsafe fn slice_len(r: *mut pg_sys::SubscriptingRef) -> Option<usize> {
    // SAFETY: a SubscriptingRef's subscript lists (an omitted bound is a NULL entry).
    unsafe {
        let (lo, hi) = (args((*r).reflowerindexpr), args((*r).refupperindexpr));
        let ([l], [h]) = (&lo[..], &hi[..]) else { return None };
        if !(*r).refassgnexpr.is_null() || l.is_null() || h.is_null() || const_int(*l) != Some(1) {
            return None;
        }
        const_int(*h).filter(|&n| n >= 1).map(|n| n as usize)
    }
}

/// The scan's tuple from the statement's targets and HAVING (ruling A1): every `Aggref`, once,
/// outside the subexpressions equal to a key, with the largest `n` of its `[1:n]` slices when
/// every use of it is one (a collect's limit); Err with the first other column reference.
unsafe fn tuple_aggrefs(roots: &[*mut pg_sys::Node], keys: &[*mut pg_sys::Node]) -> Result<Vec<(*mut pg_sys::Aggref, Option<usize>)>, *mut pg_sys::Node> {
    struct W<'k> {
        keys: &'k [*mut pg_sys::Node],
        aggs: Vec<(*mut pg_sys::Aggref, Option<usize>)>,
        bad: *mut pg_sys::Node,
    }
    impl W<'_> {
        unsafe fn add(&mut self, a: *mut pg_sys::Node, slice: Option<usize>) {
            // SAFETY: Aggref nodes.
            match self.aggs.iter_mut().find(|e| unsafe { pg_sys::equal(e.0.cast(), a.cast()) }) {
                Some(e) => e.1 = e.1.zip(slice).map(|(x, y)| x.max(y)),
                None => self.aggs.push((a.cast(), slice)),
            }
        }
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
                    w.add(node, None);
                    false
                }
                pg_sys::NodeTag::T_SubscriptingRef if tag((*node.cast::<pg_sys::SubscriptingRef>()).refexpr.cast()) == pg_sys::NodeTag::T_Aggref && slice_len(node.cast()).is_some() => {
                    w.add((*node.cast::<pg_sys::SubscriptingRef>()).refexpr.cast(), slice_len(node.cast()));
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

/// Whether every filter whose value's conversion can fail (on a numeric(p,s) column or array: a
/// value not at the column's scale) has a `Const` value that converts as the scan converts it
/// (`pred::const_converts`): the engine's tree is then exact without a heap recheck. Other kinds,
/// unconstrained numerics and numranges included, take any value expression.
pub(crate) unsafe fn exact_filters(p: &crate::scan::pred::PlanPred, index: pg_sys::Oid, exprs: &[*mut pg_sys::Node]) -> bool {
    use crate::scan::pred::{FilterKind, PlanPred};
    // SAFETY: the planner's expressions; the index's descriptor.
    unsafe {
        match p {
            // a dis-max too: every child must be exact (to_engine makes an inexact filter True)
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().all(|c| exact_filters(c, index, exprs)),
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
                if !matches!(elem, ColumnKind::Numeric { .. }) || matches!(kind, FilterKind::IsNull | FilterKind::Test(_)) {
                    return true;
                }
                exprs.get(*arg as usize).is_some_and(|&e| crate::scan::pred::const_converts(p, e, &desc) == Some(true))
            }
            _ => true,
        }
    }
}

/// The Row-mode bitbm25 paths of `rel`, bare or under the projection `apply_scanjoin_target_to_paths`
/// puts above them whenever the grouping input target differs from the rel's (B2), its partial
/// paths among them: a Gather over a partial path can take the serial path's place in `pathlist`
/// (`add_path`), and the aggregate scan, serial itself, is made from either one's tree.
unsafe fn row_paths(rel: *mut pg_sys::RelOptInfo) -> Vec<*mut pg_sys::CustomPath> {
    // SAFETY: the planner's paths, read by their tags.
    unsafe {
        let partial = PgList::<pg_sys::Path>::from_pg((*rel).partial_pathlist);
        PgList::<pg_sys::Path>::from_pg((*rel).pathlist)
            .ptrs()
            .chain(partial.ptrs())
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
    // SAFETY: our paths.
    unsafe { note_text(paths, format!("{} ({})", n.what, n.rule.message())) }
}

unsafe fn note_text(paths: &[*mut pg_sys::CustomPath], text: String) {
    crate::scan::plan::warn(|| format!("aggregate not pushed down: {text}"));
    // SAFETY: our paths' private lists, whose first element is the Private.
    unsafe {
        for &cp in paths {
            let old = PgList::<pg_sys::Node>::from_pg((*cp).custom_private);
            let mut p = Private::from_list((*cp).custom_private);
            p.agg_note = text.clone();
            let mut l = PgList::<pg_sys::Node>::from_pg(p.to_list());
            for i in 1..old.len() {
                l.push(old.at(i).unwrap());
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

/// What both hooks start from: the rel's Row-mode bitbm25 paths, and the scan they share (its
/// Private, its values, its index and descriptor).
struct Base {
    paths: Vec<*mut pg_sys::CustomPath>,
    private: Private,
    exprs: Vec<*mut pg_sys::Node>,
    info: *mut pg_sys::IndexOptInfo,
    desc: std::sync::Arc<Descriptor>,
}

/// Whether an aggregate can be computed from `tree` alone, over `index` and the values `exprs`: no
/// residual (row-level security's quals are residuals) and no typed jsonb filter, and each constant
/// exact. (A numeric filter whose value isn't a constant exact at the column's scale would be True
/// in the engine's tree: Postgres rechecks it, but an aggregate scan has no heap qual.)
unsafe fn exact(tree: &Tree, index: pg_sys::Oid, exprs: &[*mut pg_sys::Node]) -> bool {
    // SAFETY: the planner's expressions.
    !tree.pred.has_residual() && !tree.pred.has_json_typed_filter() && unsafe { exact_filters(&tree.pred, index, exprs) }
}

/// `input`'s scan, whose Row-mode paths are `paths`, when its tree holds every restriction entirely
/// and exactly (`exact`) and the setting is on (off: the note says so). None: no aggregate path.
unsafe fn base(input: *mut pg_sys::RelOptInfo, paths: Vec<*mut pg_sys::CustomPath>) -> Option<Base> {
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let &cp = paths.first()?;
        if !enabled() {
            note_text(&paths, "bitbm25.enable_aggregate_scan is off".into());
            return None;
        }
        let private = Private::from_list((*cp).custom_private);
        // part B's scoring (a policy, a variant, max_score, explain_score) runs in the row scan:
        // this scan's score is the default (a policy's call binds as the plain score_bound)
        if private.scores.needs_execution() {
            return None;
        }
        let exprs: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg(PgList::<pg_sys::Node>::from_pg((*cp).custom_private).at(1).unwrap_or(std::ptr::null_mut()).cast()).ptrs().collect();
        if !exact(&private.tree, private.index, &exprs) {
            return None;
        }
        let info = PgList::<pg_sys::IndexOptInfo>::from_pg((*input).indexlist).ptrs().find(|&i| (*i).indexoid == private.index)?;
        let rel = PgRelation::with_lock(private.index, pg_sys::NoLock as pg_sys::LOCKMODE);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        Some(Base { paths, private, exprs, info, desc })
    }
}

/// The scans of `input` that no path of it makes and an aggregate can: one for each live index
/// whose tree holds every restriction exactly (there may be none, or a cheaper path kept the
/// index's scan out), where an aggregate's FILTER holds a `==>`. Postgres tests that on every row,
/// so the index's own rows are worth reading even with nothing to narrow them. No other aggregate
/// is offered this: `SELECT count(*) FROM t` plans as ever.
unsafe fn whole_index(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo) -> Vec<Base> {
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let rte = *(*root).simple_rte_array.add((*input).relid as usize);
        if !enabled() || !crate::scan::shape::filters_match(root) || !(*rte).tablesample.is_null() || !(*input).lateral_relids.is_null() || pg_sys::is_dummy_rel(input) {
            return Vec::new();
        }
        let Some(ops) = crate::scan::match_operators() else { return Vec::new() };
        crate::scan::shape::eligible(root, input, |i| (*i).predOK)
            .into_iter()
            .filter_map(|info| {
                let rel = PgRelation::with_lock((*info).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
                let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
                let mut built = crate::scan::pred::build(root, input, info, &desc, ops, &[]);
                if !exact(&built.tree, (*info).indexoid, &built.exprs) {
                    return None;
                }
                if (*input).baserestrictinfo.is_null() {
                    built.tree.pred = PlanPred::True; // (EXPLAIN says so)
                }
                Some(Base { paths: Vec::new(), private: Private::row_scan(info, built.tree, Default::default(), pg_sys::InvalidOid), exprs: built.exprs, info, desc })
            })
            .collect()
    }
}

/// Whether column `attno` of `table`, NOT NULL by the catalog, has a value in every row that a snapshot
/// of this statement can see. The catalog is read as it is now: an older snapshot still sees the rows
/// without one that were deleted before the column became NOT NULL. So the change must precede every
/// snapshot here, as `get_relation_info` asks of an index with `indcheckxmin`; else the plan is not kept.
unsafe fn never_null(root: *mut pg_sys::PlannerInfo, table: pg_sys::Oid, attno: i16) -> bool {
    // SAFETY: catalog rows, whose headers are read; the transaction's own state.
    unsafe {
        let long_since = |row: pg_sys::HeapTuple| {
            let h = (*row).t_data;
            let (frozen, xmin) = (pg_sys::HEAP_XMIN_FROZEN as u16, (*h).t_choice.t_heap.t_xmin);
            (*h).t_infomask & frozen == frozen
                || pg_sys::TransactionIdPrecedes(xmin, pg_sys::TransactionXmin)
                // (a change of our own: each later statement's snapshot is newer, unless there is but one)
                || pg_sys::TransactionIdIsCurrentTransactionId(xmin) && pg_sys::XactIsoLevel < pg_sys::XACT_REPEATABLE_READ as i32
        };
        let column = pg_sys::SearchSysCache2(pg_sys::SysCacheIdentifier::ATTNUM as i32, pg_sys::Datum::from(table), pg_sys::Datum::from(attno));
        let mut known = !column.is_null() && long_since(column);
        if !column.is_null() {
            pg_sys::ReleaseSysCache(column);
        }
        // (a constraint validated later leaves the column's row as it was)
        #[cfg(feature = "pg18")]
        {
            let constraint = pg_sys::findNotNullConstraintAttnum(table, attno);
            known = known && !constraint.is_null() && long_since(constraint);
        }
        if !known {
            (*(*root).glob).transientPlan = true;
        }
        known
    }
}

/// Whether `index` holds every row that the aggregates of `scan` read under `tree`. An index of
/// texts alone leaves out a row whose texts are all NULL. No such row matters if a text column is
/// NOT NULL (`never_null`), or if WHERE or each aggregate's FILTER asks for a match, which such a row
/// never is. (A key is a covered column, so an index that computes groups holds every row.)
unsafe fn holds_every_row(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, tree: &Tree, scan: &AggScan) -> bool {
    // SAFETY: the planner's relation and index info: a heap attribute (0: an expression) per key.
    let not_null = |f: &crate::descriptor::FieldDesc| unsafe {
        let attno = *(*index).indexkeys.add(f.column as usize - 1);
        attno > 0 && pg_sys::bms_is_member(attno, (*input).notnullattnums) && never_null(root, (*(*(*root).simple_rte_array.add((*input).relid as usize))).relid, attno as i16)
    };
    let leaves_them_out = |p: &PlanPred| !Tree { pred: p.clone(), ..tree.clone() }.admits_every_row_given(false);
    desc.base.indexes_every_row || desc.base.fields.iter().any(not_null) || leaves_them_out(&tree.pred) || scan.aggs().iter().all(|a| a.filter.as_ref().is_some_and(leaves_them_out))
}

/// Each aggregate's plan, its FILTER's tree (its leaves and values joining `tree`, `exprs`: B3), and
/// its argument.
unsafe fn agg_plans(cx: &Cx, aggrefs: &[(*mut pg_sys::Aggref, Option<usize>)], tree: &mut Tree, exprs: &mut Vec<*mut pg_sys::Node>) -> Result<(Vec<AggPlan>, Vec<Option<*mut pg_sys::Node>>), NotPushed> {
    // SAFETY: Aggrefs of the statement.
    unsafe {
        let (mut plans, mut agg_args) = (Vec::new(), Vec::new());
        for &(a, limit) in aggrefs {
            let (mut plan, arg) = cx.agg_plan(a)?;
            if let (Agg::Collect { limit: l, .. }, Fin::ArrayAgg) = (&mut plan.agg, &plan.fin) {
                *l = limit;
            }
            if !(*a).aggfilter.is_null() {
                plan.filter = Some(cx.filter(a, tree, exprs)?);
            }
            plans.push(plan);
            agg_args.push(arg);
        }
        Ok((plans, agg_args))
    }
}

/// What planning takes an aggregate scan to be.
struct StateEstimate {
    /// The groups (1 without keys).
    groups: f64,
    /// What its temporary files cost before its first group and after it (`cost::spill`).
    spill: (f64, f64),
    /// A FILTER holds a `==>`, which Postgres's aggregation would test on each row, and the scan is
    /// one of the relation's own: the only plan.
    alone: bool,
}

/// The groups `keys` make of `input`'s rows, and the bytes the scan's state takes
/// by Postgres's own group estimates and column widths, or as the engine has it for groups that it
/// holds in words (`bytes_in_words`), whichever is less, with what the engine keeps beside the
/// groups (`Search::aggregate_by`'s charges, I1); a note when it exceeds work_mem, unless a FILTER
/// holds a `==>`. Any other plan tests that on each row, which costs far more than the temporary files
/// that this one is priced with. A group count
/// estimated without statistics is a guess (I2): the memory check takes the input rows for it, an
/// upper bound, while the path's rows keep the guess.
/// `scanned`: a path of `input` makes the scan (`base`). `columns`: the index's, for the engine.
unsafe fn state_estimate(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, columns: &[ColumnSpec], keys: &[*mut pg_sys::Node], scan: &AggScan, agg_args: &[Option<*mut pg_sys::Node>], scanned: bool) -> Result<StateEstimate, NotPushed> {
    // SAFETY: the planner's structures and expressions of the rel.
    unsafe {
        let rows = (*input).rows.max(1.0);
        let rte = *(*root).simple_rte_array.add((*input).relid as usize);
        let width = |e: *mut pg_sys::Node| -> f64 {
            let s = strip(e);
            let w = if tag(s) == pg_sys::NodeTag::T_Var && (*s.cast::<pg_sys::Var>()).varno as u32 == (*input).relid { pg_sys::get_attavgwidth((*rte).relid, (*s.cast::<pg_sys::Var>()).varattno) } else { 0 };
            (if w > 0 { w } else { pg_sys::get_typavgwidth(pg_sys::exprType(e), pg_sys::exprTypmod(e)) }) as f64
        };
        // (the estimate, the groups the memory check takes)
        let groups_of = |exprs: &[*mut pg_sys::Node]| -> (f64, f64) {
            if exprs.is_empty() {
                return (1.0, 1.0);
            }
            let mut info = pg_sys::EstimationInfo::default();
            let g = pg_sys::estimate_num_groups(root, node_list(exprs), rows, std::ptr::null_mut(), &mut info).max(1.0);
            (g, if info.flags & pg_sys::SELFLAG_USED_DEFAULT != 0 { rows } else { g })
        };
        let (groups, held) = groups_of(keys);
        let mut bytes = held * (96.0 + keys.iter().map(|&k| width(k)).sum::<f64>());
        for (plan, arg) in scan.aggs().iter().zip(agg_args) {
            bytes += match (&plan.fin, arg) {
                (Fin::CountDistinct | Fin::SumDistinct | Fin::AvgDistinct | Fin::Facet { .. }, Some(arg)) => {
                    let mut by = keys.to_vec();
                    by.push(*arg);
                    groups_of(&by).1 * (width(*arg) + 48.0)
                }
                (Fin::ArrayAgg | Fin::StringAgg { .. }, Some(arg)) => {
                    let kept = if let Agg::Collect { limit: Some(n), .. } = plan.agg { held * n as f64 } else { rows };
                    rows.min(kept) * (width(*arg) + 32.0)
                }
                (Fin::Percentile { cont: true, .. }, _) => rows * 24.0,
                (Fin::Percentile { cont: false, .. }, Some(arg)) => rows * (width(*arg) + 24.0),
                _ => held * 64.0,
            };
        }
        // beside the groups: each distinct FILTER's bitmap, a bit per row of the index; for a
        // collect ordered by score, 32 bytes a match; the rows' visibility, 24 bytes a match on
        // pages not all-visible and 16 to 24 a block of 64 rows with matches
        let tuples = (*input).tuples.max(rows);
        let mut filters: Vec<&PlanPred> = Vec::new();
        for f in scan.aggs().iter().filter_map(|a| a.filter.as_ref()) {
            if !filters.contains(&f) {
                filters.push(f);
            }
        }
        let mut beside = filters.len() as f64 * tuples / 8.0;
        let scored = scan.aggs().iter().any(|a| matches!(&a.agg, Agg::Collect { order, .. } if order.contains(&SortKey::Score)));
        if scored {
            beside += rows * 32.0;
        }
        let hidden = 1.0 - (*input).allvisfrac;
        beside += rows * hidden * 24.0 + rows.min((tuples / 64.0).ceil()) * (16.0 + 8.0 * hidden);
        let work_mem = pg_sys::work_mem as f64 * 1024.0;
        // Many names or float sums take more in words than that. The lesser is safe though it may be too
        // low: it only decides whether the scan is planned and what files it is charged for. A run is held
        // to its own budget (`budget`, four times work_mem) whatever was planned, and past it writes files.
        // (Within work_mem the scan is planned and has no files, whatever the lesser is: it isn't asked for.)
        if bytes + beside > work_mem {
            let aggs: Vec<Agg> = scan.aggs().iter().map(|a| a.agg.clone()).collect();
            if let Some(in_words) = bitbm25::bytes_in_words(&aggs, &scan.keys(), columns, held.ceil() as usize) {
                bytes = bytes.min(in_words as f64);
            }
        }
        bytes += beside;
        let matches = filters.iter().any(|f| f.has_leaf());
        if bytes > work_mem && !matches {
            return Err(NotPushed { rule: Rule::AggregateUnsupported, what: format!("estimated state of {} bytes exceeds work_mem", bytes as u64) });
        }
        // (a row on file: where it stands, its FILTERs' results, its score)
        let width = 8.0 + 4.0 * (filters.len().div_ceil(32) + scored as usize) as f64;
        Ok(StateEstimate { groups, spill: crate::scan::cost::spill(rows, width, bytes, memory() as f64), alone: scanned && matches })
    }
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
thread_local! {
    /// The engine aggregates of the last aggregate scan planned in this backend, as Debug text
    /// (tests: `bitbm25.test_aggs`).
    pub(crate) static LAST_AGGS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// The aggregate scan's `custom_private`: the scan's Private (no keys, no scores, no limit; `tree`
/// with the FILTERs' leaves), the heap, the rel, the plan, the tuple's expressions, HAVING, and the
/// scan's values (indexed expressions NULLed: this scan reads no row).
unsafe fn agg_private(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, mut private: Private, tree: Tree, scan: &AggScan, tuple: &[*mut pg_sys::Node], having: *mut pg_sys::Node, exprs: &[*mut pg_sys::Node]) -> *mut pg_sys::List {
    // SAFETY: nodes of the planner's memory.
    unsafe {
        let rte = *(*root).simple_rte_array.add((*input).relid as usize);
        (private.keys, private.key_names, private.scores, private.k, private.tree) = (Vec::new(), Vec::new(), Default::default(), -1, tree);
        let mut list = PgList::<pg_sys::Node>::from_pg(private.to_list());
        list.push(pg_sys::makeInteger((*rte).relid.to_u32() as i64 as _).cast());
        list.push(pg_sys::makeInteger((*input).relid as i64 as _).cast());
        let bytes = scan.encode();
        #[cfg(any(test, feature = "pg_test"))]
        LAST_AGGS.with(|l| *l.borrow_mut() = format!("{:?}", scan.aggs().iter().map(|a| &a.agg).collect::<Vec<_>>()));
        list.push(pg_sys::makeConst(pg_sys::BYTEAOID, -1, pg_sys::InvalidOid, -1, bytes.as_slice().into_datum().unwrap(), false, false).cast());
        list.push(node_list(tuple).cast());
        list.push(pg_sys::copyObjectImpl(having.cast()).cast());
        let leaf_keys: std::collections::BTreeSet<u16> = private.tree.leaves.iter().map(|l| l.key).collect();
        let values: Vec<*mut pg_sys::Node> = exprs.iter().enumerate().map(|(i, &e)| if leaf_keys.contains(&(i as u16)) { pg_sys::makeNullConst(pg_sys::TEXTOID, -1, pg_sys::InvalidOid).cast() } else { e }).collect();
        list.push(node_list(&values).cast());
        list.into_pg()
    }
}

/// A count node's path in `output` (`alone`: as its only path).
unsafe fn add_count_path(output: *mut pg_sys::RelOptInfo, target: *mut pg_sys::PathTarget, rows: f64, cost: (f64, f64), private: *mut pg_sys::List, child: Option<*mut pg_sys::CustomPath>, alone: bool) {
    // SAFETY: a path as `count_path` makes it.
    unsafe {
        let p = count_path(output, target, rows, cost, private, child);
        if alone {
            (*output).pathlist = node_list(&[p.cast()]);
        } else {
            pg_sys::add_path(output, p.cast());
        }
    }
}

/// A count node's path of `parent`, not added to it.
unsafe fn count_path(parent: *mut pg_sys::RelOptInfo, target: *mut pg_sys::PathTarget, rows: f64, (startup, total): (f64, f64), private: *mut pg_sys::List, child: Option<*mut pg_sys::CustomPath>) -> *mut pg_sys::CustomPath {
    // SAFETY: a CustomPath made as makeNode makes it.
    unsafe {
        let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
        (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
        (*p).path.parent = parent;
        (*p).path.pathtarget = target;
        (*p).path.rows = rows;
        (*p).path.startup_cost = startup;
        (*p).path.total_cost = total;
        if let Some(c) = child {
            (*p).path.pathkeys = (*c).path.pathkeys;
            (*p).custom_paths = node_list(&[c.cast()]);
        }
        (*p).custom_private = private;
        (*p).methods = &raw const crate::scan::count::PATH_METHODS;
        p
    }
}

/// The `create_upper_paths_hook`'s work at `UPPERREL_GROUP_AGG`: beside Postgres's aggregation, an
/// aggregate scan that computes the statement's keys and aggregates in the index, when the query
/// is one table whose restrictions the tree holds entirely and exactly, and every key and
/// aggregate is one the engine computes as Postgres does. Otherwise the note says why. Where no
/// scan of the table is left to compute it from, an aggregate whose FILTER holds a `==>` can be
/// computed from the whole index (`whole_index`).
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
        {
            return;
        }
        if (*(*(*root).simple_rte_array.add((*input).relid as usize))).inh {
            return partition_counts(root, input, output);
        }
        let paths = row_paths(input);
        if paths.is_empty() && !crate::scan::shape::has_filter(root) {
            return;
        }
        let bases = if paths.is_empty() { whole_index(root, input) } else { base(input, paths).into_iter().collect() };
        for base in bases {
            group_path(root, input, output, base);
        }
    }
}

/// `create_group_paths`' aggregate scan over one base.
unsafe fn group_path(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo, Base { paths, private, mut exprs, info, desc }: Base) {
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let parse = (*root).parse;
        let scanned = !paths.is_empty();
        let cx = Cx { root, rel: input, index: info, desc: &desc, columns: desc.engine_columns(), scores: private.scores.keys.clone() };
        // the FILTER trees' leaves and values join the scan's (B3)
        let mut tree = private.tree.clone();
        let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG as usize];
        let planned = (|| -> Result<Option<(AggScan, Vec<*mut pg_sys::Node>, Vec<Option<*mut pg_sys::Node>>, StateEstimate)>, NotPushed> {
            // 1. the keys, in GROUP BY order
            let (mut items, mut key_exprs) = (Vec::new(), Vec::new());
            for sgc in PgList::<pg_sys::SortGroupClause>::from_pg((*parse).groupClause).ptrs() {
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
            // 3. each aggregate, its slice's limit and its FILTER
            let (plans, agg_args) = agg_plans(&cx, &aggrefs, &mut tree, &mut exprs)?;
            items.extend(plans.into_iter().map(Item::Agg));
            let scan = AggScan { items };
            // 4. memory: Postgres's own group estimates and column widths
            let state = state_estimate(root, input, &cx.columns, &key_exprs, &scan, &agg_args, scanned)?;
            let mut tuple = key_exprs;
            tuple.extend(aggrefs.iter().map(|&(a, _)| a.cast::<pg_sys::Node>()));
            Ok(Some((scan, tuple, agg_args, state)))
        })();
        let (scan, tuple, _, StateEstimate { groups, spill, alone }) = match planned {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(n) => return note(&paths, n),
        };
        if !scanned {
            if !holds_every_row(root, input, info, &desc, &tree, &scan) {
                crate::scan::plan::warn(|| format!("aggregate not computed in the index: {} leaves out the rows whose text is NULL. Declare a text column NOT NULL, or index another column too", crate::scan::plan::name_of((*info).indexoid)));
                return;
            }
            crate::scan::plan::check_built_with((*info).indexoid);
        }
        let est = crate::scan::cost::estimate(root, input, info, crate::scan::plan::tree_restrictions(input, &private.tree), &crate::scan::pred::key_filters(root, &private.tree, &exprs, &desc));
        // the FILTERs' own searches, where another plan can be the cheaper
        let searches = if scanned { 0.0 } else { crate::scan::cost::filter_searches(root, input, tree.leaves[private.tree.leaves.len()..].iter().map(|l| (exprs[l.key as usize], exprs[l.query as usize]))) };
        // (no per-row charge for the aggregates and keys: Postgres's Agg charges its transition
        // and grouping work per row above its scan, and the engine's replaces it, so the same
        // charge here would only tie this path with the row scan where no page is all-visible)
        let cost = crate::scan::cost::count(&est, input) + searches + groups * pg_sys::cpu_tuple_cost + spill.0;
        // 5. the path
        let rows = if scan.keys().is_empty() { 1.0 } else { groups };
        let list = agg_private(root, input, private, tree, &scan, &tuple, (*parse).havingQual, &exprs);
        add_count_path(output, target, rows, (cost, cost + spill.1), list, None, alone);
    }
}

/// The partitions of the partitioned `rel` that pruning left, those of its partitioned partitions
/// among them. None: `rel` isn't partitioned, or one of them has children of another kind.
unsafe fn live_leaves(rel: *mut pg_sys::RelOptInfo, root: *mut pg_sys::PlannerInfo, leaves: &mut Vec<*mut pg_sys::RelOptInfo>) -> Option<()> {
    // SAFETY: the planner's structures: a partitioned rel's `part_rels` has its `nparts`, NULL where pruned.
    unsafe {
        if (*rel).part_scheme.is_null() || (*rel).part_rels.is_null() {
            return None;
        }
        for i in 0..(*rel).nparts as usize {
            let part = *(*rel).part_rels.add(i);
            if part.is_null() || pg_sys::is_dummy_rel(part) {
                continue;
            }
            match (*(*(*root).simple_rte_array.add((*part).relid as usize))).inh {
                true => live_leaves(part, root, leaves)?,
                false => leaves.push(part),
            }
        }
        Some(())
    }
}

/// `create_group_paths` over a partitioned table, for `count`s without GROUP BY: each partition's
/// are computed in its own index, and Postgres's Append and Aggregate add them up, planned as its
/// partitionwise aggregation is. (A count's partial result is a count.) Only where the index of
/// every partition that is left can: Postgres's plan over the partitions' row scans serves the rest.
unsafe fn partition_counts(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo) {
    // SAFETY: the planner's structures, read as the planner leaves them; paths and targets made by
    // its own functions, with the arguments `create_partitionwise_grouping_paths` gives them.
    unsafe {
        let parse = (*root).parse;
        let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG as usize];
        let mut roots: Vec<*mut pg_sys::Node> = args((*target).exprs);
        roots.push((*parse).havingQual);
        let Ok(aggrefs) = tuple_aggrefs(&roots, &[]) else { return };
        let is_count = |a: *mut pg_sys::Aggref| {
            matches!((*a).aggfnoid.to_u32(), pg_sys::F_COUNT_ | pg_sys::F_COUNT_ANY) && (*a).aggdistinct.is_null() && (*a).aggorder.is_null() && (*a).aggfilter.is_null()
        };
        if !(*parse).groupClause.is_null() || aggrefs.is_empty() || !aggrefs.iter().all(|&(a, _)| is_count(a)) {
            return;
        }
        let mut leaves = Vec::new();
        // with fewer matches than about 34 a partition, its row scan, planned already, is as quick as
        // planning and running a count (measured with their pages in memory)
        if live_leaves(input, root, &mut leaves).is_none() || leaves.is_empty() || (*input).rows < 32.0 * leaves.len() as f64 {
            return;
        }
        let rows: Vec<_> = leaves.iter().map(|&leaf| row_paths(leaf)).collect();
        let every: Vec<_> = rows.concat(); // a reason not to count is each partition's
        if !enabled() {
            return note_text(&every, "bitbm25.enable_aggregate_scan is off".into());
        }
        let Some(bases) = leaves.iter().zip(rows).map(|(&leaf, paths)| base(leaf, paths)).collect::<Option<Vec<Base>>>() else { return };
        let partial = |a: *mut pg_sys::Node| {
            let a = pg_sys::copyObjectImpl(a.cast()).cast::<pg_sys::Aggref>();
            pg_sys::mark_partial_aggref(a, pg_sys::AggSplit::AGGSPLIT_INITIAL_SERIAL);
            a.cast::<pg_sys::Node>()
        };
        let partial_target = |aggs: &[*mut pg_sys::Node]| {
            let t = pg_sys::create_empty_pathtarget();
            aggs.iter().for_each(|&a| pg_sys::add_column_to_pathtarget(t, partial(a).cast(), 0));
            pg_sys::set_pathtarget_cost_width(root, t)
        };
        let mut counts = Vec::new();
        for (leaf, Base { private, mut exprs, info, desc, .. }) in leaves.into_iter().zip(bases) {
            let of_leaf: Vec<*mut pg_sys::Node> = aggrefs.iter().map(|&(a, _)| pg_sys::adjust_appendrel_attrs_multilevel(root, a.cast(), leaf, input)).collect();
            let cx = Cx { root, rel: leaf, index: info, desc: &desc, columns: desc.engine_columns(), scores: private.scores.keys.clone() };
            let mut tree = private.tree.clone();
            let planned = agg_plans(&cx, &of_leaf.iter().map(|&a| (a.cast(), None)).collect::<Vec<_>>(), &mut tree, &mut exprs).and_then(|(plans, agg_args)| {
                let scan = AggScan { items: plans.into_iter().map(Item::Agg).collect() };
                let state = state_estimate(root, leaf, &cx.columns, &[], &scan, &agg_args, true)?;
                Ok((scan, state))
            });
            let (scan, StateEstimate { spill, .. }) = match planned {
                Ok(p) => p,
                Err(n) => return note(&every, n),
            };
            let est = crate::scan::cost::estimate(root, leaf, info, crate::scan::plan::tree_restrictions(leaf, &private.tree), &crate::scan::pred::key_filters(root, &private.tree, &exprs, &desc));
            let cost = crate::scan::cost::count(&est, leaf) + pg_sys::cpu_tuple_cost + spill.0;
            let leaf_target = partial_target(&of_leaf);
            let list = agg_private(root, leaf, private, tree, &scan, &args((*leaf_target).exprs), std::ptr::null_mut(), &exprs);
            counts.push(count_path(leaf, leaf_target, 1.0, (cost, cost + spill.1), list, None).cast::<pg_sys::Node>());
        }
        let all = pg_sys::create_append_path(root, input, node_list(&counts), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0, false, -1.0);
        let aggs: Vec<*mut pg_sys::Node> = aggrefs.iter().map(|&(a, _)| a.cast()).collect();
        (*all).path.pathtarget = partial_target(&aggs);
        let mut costs = pg_sys::AggClauseCosts::default();
        let split = pg_sys::AggSplit::AGGSPLIT_FINAL_DESERIAL;
        pg_sys::get_agg_clause_costs(root, split, &mut costs);
        let sum = pg_sys::create_agg_path(root, output, all.cast(), target, pg_sys::AggStrategy::AGG_PLAIN, split, std::ptr::null_mut(), (*parse).havingQual.cast(), &costs, 1.0);
        pg_sys::add_path(output, sum.cast());
    }
}

/// LIMIT + OFFSET when both are constants, neither negative, and their sum an i64 (M10; a NULL
/// OFFSET is 0); None otherwise, and for no LIMIT or `WITH TIES`.
unsafe fn limit_and_offset(parse: *mut pg_sys::Query) -> Option<i64> {
    // SAFETY: the statement's LIMIT and OFFSET, folded to Consts by the planner when constant.
    unsafe {
        let int8 = |n: *mut pg_sys::Node| -> Option<Option<i64>> {
            let c = (tag(n) == pg_sys::NodeTag::T_Const).then(|| n.cast::<pg_sys::Const>())?;
            Some((!(*c).constisnull).then(|| (*c).constvalue.value() as i64))
        };
        if (*parse).limitCount.is_null() || (*parse).limitOption != pg_sys::LimitOption::LIMIT_OPTION_COUNT {
            return None;
        }
        let limit = int8((*parse).limitCount)??;
        let offset = if (*parse).limitOffset.is_null() { 0 } else { int8((*parse).limitOffset)?.unwrap_or(0) };
        (limit >= 0 && offset >= 0).then(|| limit.checked_add(offset)).flatten()
    }
}

/// The distinct `WindowFunc`s of `roots` (by `equal()`).
unsafe fn window_funcs(roots: &[*mut pg_sys::Node]) -> Vec<*mut pg_sys::WindowFunc> {
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is the Vec.
        unsafe {
            if node.is_null() {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_WindowFunc {
                let found = &mut *cx.cast::<Vec<*mut pg_sys::WindowFunc>>();
                if !found.iter().any(|&f| pg_sys::equal(f.cast(), node.cast())) {
                    found.push(node.cast());
                }
                return false;
            }
            pg_sys::expression_tree_walker_impl(node, Some(walk), cx)
        }
    }
    let mut found = Vec::new();
    for &r in roots {
        // SAFETY: as above.
        unsafe { walk(r, (&mut found as *mut Vec<*mut pg_sys::WindowFunc>).cast()) };
    }
    found
}

/// A window aggregate as the `Aggref` of the same call (M10): its arguments, `*` and FILTER, so the
/// one recognizer reads both.
unsafe fn aggref_of(f: *mut pg_sys::WindowFunc) -> *mut pg_sys::Aggref {
    // SAFETY: an Aggref node made as makeNode makes it, over the WindowFunc's own expressions.
    unsafe {
        let a = pg_sys::palloc0(std::mem::size_of::<pg_sys::Aggref>()).cast::<pg_sys::Aggref>();
        (*a).xpr.type_ = pg_sys::NodeTag::T_Aggref;
        (*a).aggfnoid = (*f).winfnoid;
        (*a).aggtype = (*f).wintype;
        (*a).aggcollid = (*f).wincollid;
        (*a).inputcollid = (*f).inputcollid;
        // (ruleutils names the function by its argument types, for the notes)
        let (mut tes, mut types) = (PgList::<pg_sys::TargetEntry>::new(), std::ptr::null_mut());
        for (i, e) in args((*f).args).into_iter().enumerate() {
            tes.push(pg_sys::makeTargetEntry(e.cast(), (i + 1) as i16, std::ptr::null_mut(), false));
            types = pg_sys::lappend_oid(types, pg_sys::exprType(e));
        }
        (*a).args = tes.into_pg();
        (*a).aggargtypes = types;
        (*a).aggfilter = (*f).aggfilter;
        (*a).aggstar = (*f).winstar;
        (*a).aggkind = pg_sys::AGGKIND_NORMAL as std::ffi::c_char;
        (*a).location = (*f).location;
        a
    }
}

/// The `create_upper_paths_hook`'s work at `UPPERREL_WINDOW` (ruling A11; B1, B2, M10, N1): window
/// aggregates `OVER ()` beside an ordered LIMIT, over one table whose tree holds every restriction
/// exactly. A count node computes them once, over every match (the frame of an empty window is
/// the whole result, as WindowAgg's), and returns its child's rows, the ordered scan's stopped at
/// LIMIT + OFFSET, each followed by their values. Not offered with GROUP BY or aggregates (the
/// window runs over groups), a partition, an order or a frame, or without LIMIT (nothing gained).
pub(crate) unsafe fn create_window_paths(root: *mut pg_sys::PlannerInfo, input: *mut pg_sys::RelOptInfo, output: *mut pg_sys::RelOptInfo) {
    use pg_sys::UpperRelationKind::{UPPERREL_FINAL, UPPERREL_WINDOW};
    // SAFETY: the planner's structures, read as the planner leaves them.
    unsafe {
        let parse = (*root).parse;
        // (nothing above projects the window functions: the plan's placeholders stand for the
        // final targets' own, N1)
        let target = (*root).upper_targets[UPPERREL_WINDOW as usize];
        if (*parse).commandType != pg_sys::CmdType::CMD_SELECT
            || !(*parse).groupClause.is_null()
            || !(*parse).groupingSets.is_null()
            || (*parse).hasAggs
            || !(*parse).havingQual.is_null()
            || !(*parse).distinctClause.is_null()
            || (*parse).hasTargetSRFs
            || !(*parse).rowMarks.is_null()
            || target != (*root).upper_targets[UPPERREL_FINAL as usize]
            || (*input).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL
            || (*(*(*root).simple_rte_array.add((*input).relid as usize))).inh
            || pg_sys::bms_membership((*root).all_baserels) != pg_sys::BMS_Membership::BMS_SINGLETON
        {
            return;
        }
        // every window empty: no partition, no order, the default frame
        let windows = PgList::<pg_sys::WindowClause>::from_pg((*parse).windowClause);
        if windows.ptrs().any(|w| !(*w).partitionClause.is_null() || !(*w).orderClause.is_null() || (*w).frameOptions != pg_sys::FRAMEOPTION_DEFAULTS as i32) {
            return;
        }
        let Some(k) = limit_and_offset(parse) else { return };
        let Some(Base { paths, private, mut exprs, info, desc }) = base(input, row_paths(input)) else { return };
        // the ordered path that gives the statement's whole order (B2: under its projection)
        let Some(&ordered) = paths.iter().find(|&&p| Private::from_list((*p).custom_private).ordered() && pg_sys::compare_pathkeys((*p).path.pathkeys, (*root).sort_pathkeys) == pg_sys::PathKeysComparison::PATHKEYS_EQUAL) else { return };
        let cx = Cx { root, rel: input, index: info, desc: &desc, columns: desc.engine_columns(), scores: private.scores.keys.clone() };
        let mut tree = private.tree.clone();
        let funcs = window_funcs(&args((*target).exprs));
        let planned = (|| -> Result<(AggScan, StateEstimate), NotPushed> {
            let mut aggrefs = Vec::new();
            for &f in &funcs {
                let a = aggref_of(f);
                if !(*f).winagg || !(*f).runCondition.is_null() {
                    return Err(cx.no(Rule::AggregateUnsupported, a.cast()));
                }
                aggrefs.push((a, None));
            }
            let (plans, agg_args) = agg_plans(&cx, &aggrefs, &mut tree, &mut exprs)?;
            // (a collect without its own order would take the scan's id order, where WindowAgg
            // takes its input's: left to it)
            if let Some(i) = plans.iter().position(|p| matches!(p.fin, Fin::ArrayAgg | Fin::StringAgg { .. } | Fin::Percentile { .. })) {
                return Err(cx.no(Rule::AggregateUnsupported, aggrefs[i].0.cast()));
            }
            let scan = AggScan { items: plans.into_iter().map(Item::Agg).collect() };
            let state = state_estimate(root, input, &cx.columns, &[], &scan, &agg_args, true)?;
            Ok((scan, state))
        })();
        let (scan, StateEstimate { groups, spill, alone }) = match planned {
            Ok(p) => p,
            Err(n) => return note(&paths, n),
        };
        // the child: the ordered path stopped at LIMIT + OFFSET, emitting the window's input (the
        // rel's target since apply_scanjoin_target_to_paths), its cost bounded by k (M10)
        let child = pg_sys::palloc(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        *child = *ordered;
        // a partial path's when a Gather Merge evicted the serial one: the child runs serially,
        // over the relation's rows, not a participant's share
        (*child).path.parallel_aware = false;
        (*child).path.parallel_safe = false;
        (*child).path.parallel_workers = 0;
        (*child).path.rows = (*input).rows;
        let est = crate::scan::cost::estimate(root, input, info, crate::scan::plan::tree_restrictions(input, &private.tree), &crate::scan::pred::key_filters(root, &private.tree, &exprs, &desc));
        let mut bounded = Private::from_list((*ordered).custom_private);
        (bounded.k, bounded.first) = (k, crate::scan::cost::first_refill(&est, k));
        let mut list = PgList::<pg_sys::Node>::from_pg(bounded.to_list());
        PgList::<pg_sys::Node>::from_pg((*ordered).custom_private).ptrs().skip(1).for_each(|n| list.push(n));
        (*child).custom_private = list.into_pg();
        (*child).path.pathtarget = (*input).reltarget;
        let all = (*child).path.rows.max(1.0);
        let fraction = (k as f64 / all).min(1.0);
        (*child).path.rows = (k as f64).min((*child).path.rows).max(1.0);
        // as an ordered scan under a Limit of k (`row_scan`): its startup, and k/rows of the rest
        let (startup, total) = crate::scan::cost::row_scan(&est, true, k, bounded.eightfold());
        (*child).path.startup_cost = startup;
        (*child).path.total_cost = startup + (total - startup) * fraction;
        // the window aggregates: one group over every match
        let cost = crate::scan::cost::window_count(&est, input, k) + groups * pg_sys::cpu_tuple_cost + spill.0 + spill.1;
        let tuple: Vec<*mut pg_sys::Node> = funcs.iter().map(|&f| f.cast()).collect();
        let list = agg_private(root, input, private, tree, &scan, &tuple, std::ptr::null_mut(), &exprs);
        // decision 25 (option C): with a generic parameter driving the estimate, the count beside
        // the top k is the window's plan (as the relation's unordered scan goes for a top k; a
        // window function leaves the scan no k of its own, I-1)
        let alone = alone || crate::scale::ENABLE_GENERIC_ORDER_PUSHDOWN.get() && crate::scan::match_operators().is_some_and(|op| crate::scan::plan::generic_drives(root, input, op));
        add_count_path(output, target, (*child).path.rows, ((*child).path.startup_cost + cost, (*child).path.total_cost + cost), list, Some(child), alone);
    }
}

// ---- execution: the budget, errors, and Postgres's values ----

/// The engine's memory budget for one aggregate run: four times `work_mem` (spec "Cost and
/// memory": an estimate low by up to four times still runs in memory). Past it the run writes
/// temporary files (`scan::spill`).
pub(crate) fn budget() -> usize {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(bytes) = crate::mutations::agg_budget() {
        return bytes;
    }
    memory()
}

/// Four times `work_mem`, in bytes.
fn memory() -> usize {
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

/// Postgres's SQLSTATE and primary message for a pushed expression's error, by the engine's cause,
/// the Postgres function raising it and the value it names (float.c, int.c, int8.c, timestamp.c,
/// date.c of 17 and 18).
fn expression_message(cause: &str, function: &str, value: &str) -> Option<(PgSqlErrorCode, String)> {
    use PgSqlErrorCode::*;
    // (22008 is ERRCODE_DATETIME_VALUE_OUT_OF_RANGE; pgrx names it by its alias)
    let datetime = ERRCODE_DATETIME_FIELD_OVERFLOW;
    // numeric_float8 through float8in_internal: past the doubles, or a nonzero value to zero
    if cause == "float-out-of-range" {
        return Some((ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, format!("\"{value}\" is out of range for type double precision")));
    }
    let (code, message) = match cause {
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
    };
    Some((code, message.to_string()))
}

/// Raises an error of an aggregate run as Postgres's: `pushed-expression-error` with Postgres's own
/// SQLSTATE and message for its cause; memory that the allocator refused (past its budget a run
/// writes temporary files) as a failed palloc raises it; anything else as any engine error.
pub(crate) fn raise_aggregate_error(e: io::Error) -> ! {
    if let Some(bitbm25::Diagnostic::Refused { id, construct, values, .. }) = bitbm25::diagnostic(&e) {
        let value = |k: &str| values.iter().find(|v| v.0 == k).map(|v| v.1.as_str()).unwrap_or("");
        match *id {
            "agg-memory-exceeded" => crate::diag::out_of_memory(construct.clone()),
            "pushed-expression-error" => {
                if let Some((code, message)) = expression_message(value("cause"), value("function"), value("value")) {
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
    // the magnitude's decimal digits, nine a pass: its 32-bit words divided by 10^9 (a wide sum
    // has thousands of digits)
    let mut words: Vec<u32> = b.magnitude.rchunks(4).rev().map(|c| c.iter().fold(0, |w, &x| w << 8 | x as u32)).collect();
    let mut groups = Vec::new();
    while let Some(lead) = words.iter().position(|&w| w != 0) {
        words.drain(..lead);
        let mut rem = 0u64;
        for w in words.iter_mut() {
            let cur = rem << 32 | *w as u64;
            *w = (cur / 1_000_000_000) as u32;
            rem = cur % 1_000_000_000;
        }
        groups.push(rem as u32);
    }
    let mut s = groups.last().map_or("0".to_string(), u32::to_string);
    groups.iter().rev().skip(1).for_each(|g| s.push_str(&format!("{g:09}")));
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

/// `digits` / 10^`scale` as a numeric of that display scale, without a text between, where the digits fit
/// a bigint.
unsafe fn short_numeric(digits: i128, scale: i16) -> Option<pg_sys::Datum> {
    let digits = i64::try_from(digits).ok()?;
    // SAFETY: numeric.c's own, for any bigint and a scale in its range.
    (scale <= 1000).then(|| pg_sys::Datum::from(unsafe { pg_sys::int64_div_fast_to_numeric(digits, scale.into()) }))
}

/// The digits of `b`, if it is finite and they fit an i128.
fn digits_of(b: &BigSum) -> Option<i128> {
    if b.magnitude.len() > 15 || b.nan + b.pos_inf + b.neg_inf > 0 {
        return None;
    }
    let digits = b.magnitude.iter().fold(0, |d, &x| d << 8 | x as i128);
    Some(if b.negative { -digits } else { digits })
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

/// `avg` over finite floats, after Postgres's rule: `float8_accum` keeps `N`, `Sx` and `Sxx`
/// (Youngs-Cramer) and raises `value out of range: overflow` when any of them turns infinite from
/// finite inputs, even where the mean itself is finite (`avg` of 1e200 and -1e200). Which row
/// overflows depends on the order Postgres reads them, so this raises wherever some order can:
/// `N * x` or `Sx` past `f64::MAX` (n·max|x|), or a step's `N * x - Sx`, at most (n-1)·(max-min),
/// past its square root (`Sxx`'s own growth stays under that bound). An infinite or NaN input
/// never raises (Postgres's `isinf` checks; NaN orders last).
fn checked_avg(st: &AggState) {
    let (Some(Value::Float(lo)), Some(Value::Float(hi))) = (&st.min, &st.max) else { return };
    if !lo.is_finite() || !hi.is_finite() || st.count < 2 {
        return;
    }
    let n = st.count as f64;
    if n * lo.abs().max(hi.abs()) > f64::MAX || (n - 1.0) * (hi - lo) >= f64::MAX.sqrt() {
        overflow();
    }
}

/// C's `%g` (precision 6), with Postgres's snprintf's NaN and infinities (M2).
fn fmt_g(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let trim = |t: String| if t.contains('.') { t.trim_end_matches('0').trim_end_matches('.').to_string() } else { t };
    // the exponent the value has once rounded to six significant digits decides the style
    let e = format!("{x:.5e}");
    let (mantissa, exp) = e.split_once('e').expect("an exponent");
    let exp: i32 = exp.parse().expect("an integer exponent");
    if !(-4..6).contains(&exp) {
        return format!("{}e{}{:02}", trim(mantissa.to_string()), if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    trim(format!("{x:.*}", (5 - exp) as usize))
}

/// Has the engine round `percentile_cont` as this server's does (`bitbm25::set_percentile_fma`):
/// asked of the server once per backend, by two statements whose results differ by the rounding.
pub(crate) fn round_percentiles_as_server() {
    thread_local! {
        static ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if ASKED.get() {
        return;
    }
    // 0.3 of nine 0s and twenty-one 1s is the interpolation's proportion; 0.1 of (0.1, 0.2) is
    // float8_lerp's sum (every name qualified: no search_path shadows them)
    let ones = (0..30).map(|g| if g >= 9 { "1" } else { "0" }).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT pg_catalog.percentile_cont(0.3::pg_catalog.float8) WITHIN GROUP (ORDER BY x),
                (SELECT pg_catalog.percentile_cont(0.1::pg_catalog.float8) WITHIN GROUP (ORDER BY y) FROM pg_catalog.unnest('{{0.1,0.2}}'::pg_catalog.float8[]) y)
           FROM pg_catalog.unnest('{{{ones}}}'::pg_catalog.float8[]) x"
    );
    // read-only SPI (Spi::get_two's is writable: it assigns a transaction id, which a standby
    // and parallel mode refuse)
    let probe = Spi::connect(|c| c.select(&sql, Some(1), &[])?.first().get_two::<f64, f64>()).ok();
    let (proportion, lerp) = match probe {
        Some((Some(p), Some(l))) if [0.6999999999999997, 0.6999999999999993].contains(&p) && [0.11, 0.11000000000000001].contains(&l) => (p == 0.6999999999999997, l == 0.11),
        other => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("percentile_cont rounds neither with nor without fused multiply-adds here: {other:?}")).raise(),
    };
    bitbm25::set_percentile_fma(proportion, lerp);
    ASKED.set(true);
}

/// Postgres's percentile error for fraction `p` (orderedsetaggs.c), as a pushed expression's.
fn percentile_out_of_range(cont: bool, p: f64) -> ! {
    let function = if cont { "percentile_cont" } else { "percentile_disc" };
    Diag::new("pushed-expression-error", PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, format!("percentile value {} is not between 0 and 1", fmt_g(p)))
        .detail(format!("cause = percentile-out-of-range, function = {function}"))
        .hint(EXPRESSION_HINT)
        .raise()
}

/// A base-10000 `NumericVar` as `numericvar_serialize` writes it (big-endian int32 ndigits, weight,
/// sign, dscale, then int16 digits), normalized (no leading or trailing zero digit; zero is no
/// digit, weight 0, positive) (M1).
fn numericvar_out(o: &mut Vec<u8>, b: &BigSum, dscale: i32) {
    let text = big_text(&BigSum { nan: 0, pos_inf: 0, neg_inf: 0, ..b.clone() });
    let t = text.trim_start_matches('-');
    let (int, frac) = t.split_once('.').unwrap_or((t, ""));
    let int = int.trim_start_matches('0');
    // whole base-10000 digits on both sides of the point
    let (lead, tail) = ((4 - int.len() % 4) % 4, (4 - frac.len() % 4) % 4);
    let padded = format!("{}{int}{frac}{}", "0".repeat(lead), "0".repeat(tail));
    let mut digits: Vec<i16> = padded.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap().parse().unwrap()).collect();
    let mut weight = ((lead + int.len()) / 4) as i32 - 1;
    let zeros = digits.iter().take_while(|&&d| d == 0).count();
    digits.drain(..zeros);
    weight -= zeros as i32;
    while digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        weight = 0;
    }
    // NUMERIC_NEG, NUMERIC_POS (numeric.c)
    let sign: i32 = if b.negative && !digits.is_empty() { 0x4000 } else { 0 };
    for v in [digits.len() as i32, weight, sign, dscale] {
        o.extend_from_slice(&v.to_be_bytes());
    }
    digits.iter().for_each(|d| o.extend_from_slice(&d.to_be_bytes()));
}

/// The moments' state as the aggregate's deserializer reads it (A9, M1): `numeric_poly_*` (int2,
/// int4): N, Σx, Σx²; `numeric_*` (int8, numeric): N (NaN and infinities apart), Σx, Σx², maxScale
/// and maxScaleCount, the NaN, +Inf, −Inf counts. Σx and Σx² at their own scales (A5's B4: a
/// running scale's, the largest display scale among the inputs, and twice it); only the inverse
/// transition reads maxScale, never the final functions.
fn moments_state(poly: bool, st: &AggState) -> Vec<u8> {
    let (x, x2) = match &st.moments {
        Some((Sum::Exact(x), Sum::Exact(x2))) => (x.clone(), x2.clone()),
        _ => Default::default(),
    };
    let n = st.count - x.nan - x.pos_inf - x.neg_inf;
    // (a numeric's dscale is never negative: a numeric(p,s) of s < 0 shows none)
    let (s, s2) = (x.scale.max(0) as i32, x2.scale.max(0) as i32);
    let mut o = (n as i64).to_be_bytes().to_vec();
    numericvar_out(&mut o, &x, s);
    numericvar_out(&mut o, &x2, s2);
    if !poly {
        o.extend_from_slice(&(if n > 0 { s } else { 0 }).to_be_bytes());
        for v in [st.max_scale_count, x.nan, x.pos_inf, x.neg_inf] {
            o.extend_from_slice(&(v as i64).to_be_bytes());
        }
    }
    o
}

/// The moments' finalization calls (A9), made once per scan in `cx`, the scan's query memory: one
/// hand-built call whose context is a zeroed `AggState` node (the deserializers check only that),
/// and each function's FmgrInfo.
pub(crate) struct Calls {
    cx: pg_sys::MemoryContext,
    call: Option<(*mut pg_sys::AggState, *mut pg_sys::FunctionCallInfoBaseData)>,
    fns: Vec<(pg_sys::Oid, *mut pg_sys::FmgrInfo)>,
}

impl Calls {
    pub(crate) fn new(cx: pg_sys::MemoryContext) -> Calls {
        Calls { cx, call: None, fns: Vec::new() }
    }
}

/// `finalfn(deserial(state))` through the scan's call; None when the final function returns NULL.
unsafe fn deserialize_and_finalize(calls: &mut Calls, deserial: pg_sys::Oid, finalfn: pg_sys::Oid, state: pg_sys::Datum) -> Option<pg_sys::Datum> {
    // SAFETY: nodes the size Postgres's are, in the scan's memory; builtins called with arguments
    // of their types.
    unsafe {
        let cx = calls.cx;
        let (agg, fcinfo) = *calls.call.get_or_insert_with(|| {
            let agg = pg_sys::MemoryContextAllocZero(cx, std::mem::size_of::<pg_sys::AggState>()).cast::<pg_sys::AggState>();
            (*agg).ss.ps.type_ = pg_sys::NodeTag::T_AggState;
            (agg, pg_sys::MemoryContextAllocZero(cx, std::mem::size_of::<pg_sys::FunctionCallInfoBaseData>() + 2 * std::mem::size_of::<pg_sys::NullableDatum>()).cast())
        });
        let mut call = |f: pg_sys::Oid, arg: pg_sys::Datum, nargs: i16| -> Option<pg_sys::Datum> {
            let flinfo = match calls.fns.iter().find(|x| x.0 == f) {
                Some(&(_, flinfo)) => flinfo,
                None => {
                    let flinfo = pg_sys::MemoryContextAllocZero(cx, std::mem::size_of::<pg_sys::FmgrInfo>()).cast::<pg_sys::FmgrInfo>();
                    pg_sys::fmgr_info_cxt(f, flinfo, cx);
                    calls.fns.push((f, flinfo));
                    flinfo
                }
            };
            (*fcinfo).flinfo = flinfo;
            (*fcinfo).context = agg.cast();
            (*fcinfo).fncollation = pg_sys::InvalidOid;
            (*fcinfo).isnull = false;
            (*fcinfo).nargs = nargs;
            let args = (*fcinfo).args.as_mut_slice(2);
            args[0] = pg_sys::NullableDatum { value: arg, isnull: false };
            args[1] = pg_sys::NullableDatum { value: pg_sys::Datum::from(0), isnull: false };
            let fp = (*flinfo).fn_addr.expect("a builtin");
            let d = pg_sys::ffi::pg_guard_ffi_boundary(|| fp(fcinfo));
            (!(*fcinfo).isnull).then_some(d)
        };
        // (the deserializer's second argument is the unused `internal` one)
        let state = call(deserial, state, 2)?;
        call(finalfn, state, 1)
    }
}

/// Aggregate `a`'s value from its state: (datum, is NULL). The counts come first (zero included,
/// M6), then what a group of NULL inputs still gives (array_agg's `{NULL,...}`, a percentile's
/// error); any other aggregate of no input is NULL. The value is the current memory context's;
/// the moments' calls are the scan's.
pub(crate) unsafe fn finalize(a: &AggPlan, st: &AggState, calls: &mut Calls) -> (pg_sys::Datum, bool) {
    // SAFETY: Postgres's own functions over datums of their types.
    unsafe {
        let null = (pg_sys::Datum::from(0), true);
        match &a.fin {
            Fin::Rows | Fin::Count | Fin::CountDistinct => (pg_sys::Datum::from(st.count as i64), false),
            // before any NULL rule: no row is no bucket, NULL rows are "null" (m3)
            Fin::Facet { top } => {
                let (mut buckets, mut nulls) = (Vec::with_capacity(st.buckets.len()), 0);
                for (v, n) in &st.buckets {
                    match crate::facet::FacetKey::of_value(v) {
                        Some(k) => buckets.push((k, *n)),
                        None => nulls += n,
                    }
                }
                let top = match *top {
                    Some(t) if t < 0 && st.count + nulls > 0 => crate::facet::negative_top(t),
                    t => t.map(|t| t.max(0) as u32),
                };
                let (elem, _) = crate::facet::input_kind(a.input).expect("recognized over a type facet counts");
                (crate::facet::render(buckets, st.others, nulls, top, elem), false)
            }
            // NULL only for a group with no input rows (M6)
            Fin::ArrayAgg if st.values.is_empty() => null,
            Fin::ArrayAgg => datum_of(a.result, &Value::Multi(st.values.clone().into())),
            Fin::Percentile { cont, array, fractions } => {
                // a NULL argument is NULL; one fraction is checked before the group's inputs, an
                // array's elements only for a group with inputs (orderedsetaggs.c)
                let Some(fractions) = fractions else { return null };
                let bad = fractions.iter().flatten().copied().find(|p| !(0.0..=1.0).contains(p));
                match bad {
                    Some(p) if !array => percentile_out_of_range(*cont, p),
                    _ if st.count == 0 => return null,
                    Some(p) => percentile_out_of_range(*cont, p),
                    None => {}
                }
                let mut got = st.percentiles.iter();
                let mut values: Vec<Value> = fractions.iter().map(|p| if p.is_some() { got.next().cloned().expect("a value per fraction") } else { Value::Null }).collect();
                if *array { datum_of(a.result, &Value::Multi(values.into())) } else { datum_of(a.result, &values.remove(0)) }
            }
            _ if st.count == 0 => null,
            Fin::StringAgg { delimiter } => {
                // the non-NULL inputs in order, the delimiter between them
                let parts: Vec<&[u8]> = st.values.iter().filter_map(|v| if let Value::Keyword(k) = v { Some(&k[..]) } else { None }).collect();
                let out = parts.join(delimiter.as_bytes());
                (pg_sys::Datum::from(pg_sys::cstring_to_text_with_len(out.as_ptr().cast(), out.len() as i32)), false)
            }
            Fin::Moments { deserial, finalfn } => {
                let state = moments_state(deserial.to_u32() == pg_sys::F_NUMERIC_POLY_DESERIALIZE, st);
                deserialize_and_finalize(calls, *deserial, *finalfn, state.as_slice().into_datum().unwrap()).map_or(null, |d| (d, false))
            }
            Fin::Sum | Fin::Avg | Fin::SumDistinct | Fin::AvgDistinct => {
                let avg = matches!(a.fin, Fin::Avg | Fin::AvgDistinct);
                match st.sum.as_ref() {
                    None => null,
                    Some(Sum::Exact(b)) => {
                        let digits = digits_of(b);
                        if let (false, pg_sys::INT8OID, 0, Some(sum)) = (avg, a.result, b.scale, digits.and_then(|d| i64::try_from(d).ok())) {
                            return (pg_sys::Datum::from(sum), false);
                        }
                        let n = digits.and_then(|d| short_numeric(d, b.scale)).unwrap_or_else(|| numeric_of(&big_text(b)));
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
                            checked_avg(st);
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

/// A group key's value as a datum of its type.
pub(crate) unsafe fn key_datum(k: &KeyPlan, v: &Value) -> (pg_sys::Datum, bool) {
    // SAFETY: as datum_of.
    unsafe { datum_of(k.ty, v) }
}

/// A value as a datum of type `ty`: arrays through `construct_md_array` (one dimension from 1,
/// NULL elements kept), ranges through `range_serialize` of the type's range info, the rest as
/// their scalar types.
pub(crate) unsafe fn datum_of(ty: pg_sys::Oid, v: &Value) -> (pg_sys::Datum, bool) {
    // SAFETY: datums built as their types' input would.
    unsafe {
        match v {
            Value::Multi(vs) => {
                let elem = pg_sys::get_element_type(ty);
                let (mut len, mut byval, mut align) = (0i16, false, 0 as std::ffi::c_char);
                pg_sys::get_typlenbyvalalign(elem, &mut len, &mut byval, &mut align);
                let (mut datums, mut nulls): (Vec<pg_sys::Datum>, Vec<bool>) = vs.iter().map(|x| datum_of(elem, x)).unzip();
                let (mut dims, mut lbs) = ([vs.len() as i32], [1i32]);
                let a = pg_sys::construct_md_array(datums.as_mut_ptr(), nulls.as_mut_ptr(), 1, dims.as_mut_ptr(), lbs.as_mut_ptr(), elem, len as i32, byval, align);
                (pg_sys::Datum::from(a), false)
            }
            Value::Range(r) => {
                let tc = pg_sys::lookup_type_cache(ty, pg_sys::TYPECACHE_RANGE_INFO as i32);
                let sub = (*(*tc).rngelemtype).type_id;
                let f = r.flags;
                let bound = |v: &Value, lower: bool, infinite: bool, inclusive: bool| pg_sys::RangeBound { val: if infinite || f.empty { pg_sys::Datum::from(0) } else { value_datum(v, sub).0 }, infinite, inclusive, lower };
                let (mut lo, mut hi) = (bound(&r.lower, true, f.lower_inf, f.lower_inc), bound(&r.upper, false, f.upper_inf, f.upper_inc));
                (pg_sys::Datum::from(pg_sys::range_serialize(tc, &mut lo, &mut hi, f.empty, std::ptr::null_mut())), false)
            }
            v => value_datum(v, ty),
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
            (Value::Numeric(bitbm25::Decimal::Finite { digits, scale }), _) if i64::try_from(*digits).is_ok() && *scale <= 1000 => short_numeric(*digits, *scale).expect("they fit"),
            (Value::Numeric(_) | Value::WideNumeric(_), _) => numeric_of(&v.numeric_text().unwrap_or_else(|| Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("a numeric aggregate value outside Postgres's bounds: {v:.80?}")).raise())),
            (Value::Bool(b), _) => pg_sys::Datum::from(*b),
            (Value::Date(d), _) => pg_sys::Datum::from(*d),
            (Value::Time(t), _) => pg_sys::Datum::from(*t),
            (Value::Uuid(u), _) => pgrx::Uuid::from_bytes(*u).into_datum().unwrap(),
            // the stored bytes as they are (ruling R35): a SQL_ASCII database's text needn't be UTF-8
            (Value::Keyword(k), _) => pg_sys::Datum::from(pg_sys::cstring_to_text_with_len(k.as_ptr().cast(), k.len() as i32)),
            _ => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("an aggregate value {v:?} of no column type")).raise(),
        };
        (d, false)
    }
}
