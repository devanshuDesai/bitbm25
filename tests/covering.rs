//! Piece 7, Covering (`docs/superpowers/specs/2026-12-03-covering-design.md`): conformance through
//! the public API, against the oracle.

use std::borrow::Cow;
use std::sync::Arc;

#[path = "support/tapes.rs"]
mod tapes;

use bitbm25::oracle::{self, Row};
use bitbm25::{Analyzer, BuildOptions, Builder, ColumnKind as K, ColumnSpec, Decimal, FieldSpec, Part, Pred, Schema, SchemaId, Search, SharedThreshold, SortKey, SortTuple, Value};

/// A builder holding `rows` under `s`.
fn builder_of(s: &Schema, rows: &[Row]) -> Builder {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let mut b = Builder::new(o).unwrap();
    for r in rows {
        let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
        let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
        b.add_row(r.id, &texts, &r.values[..s.columns.len().min(r.values.len())]).unwrap();
    }
    b
}

/// A segment of `rows` under `s`, and its part with the rows marked excluded left out.
fn build_rows(s: &Schema, rows: &[Row]) -> Part {
    let seg = builder_of(s, rows).finish().unwrap();
    let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
    Part::new(seg, Some(ex))
}

fn schema(kinds: &[(K, bool)]) -> Schema {
    let mut text = FieldSpec::new(Analyzer::whitespace());
    text.positions = true; // (for phrases)
    Schema::new(SchemaId { base: 7, paths: 0 }, vec![text], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect())
}

fn ids(h: &[(u64, f32)]) -> Vec<u64> {
    h.iter().map(|x| x.0).collect()
}

struct Never;
impl SharedThreshold for Never {
    fn get(&self) -> Option<SortTuple> {
        None
    }
}

mod order {
    use super::*;

    #[test]
    fn range_sort_keys_equal_oracle() {
        let s = schema(&[(K::Int, false), (K::Range(Box::new(K::Int)), false), (K::Range(Box::new(K::NumericAny)), false)]);
        let rows = oracle::random_rows(3, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
        for col in [1u16, 2] {
            for (desc, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
                for first in [true, false] {
                    let key = SortKey::Column { col, desc, nulls_first };
                    let keys = if first { vec![key] } else { vec![SortKey::Column { col: 0, desc: false, nulls_first: false }, key] };
                    let want: Vec<u64> = oracle::search(&live, &s, &Pred::True, &keys).into_iter().map(|x| x.0).collect();
                    let got: Vec<(u64, f32)> = Search::new(parts.clone(), Pred::True).unwrap().order(keys.clone()).unwrap().cursor().map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&got), want, "col {col} desc {desc} nulls_first {nulls_first} first {first}");
                    let top: Vec<(u64, f32)> = Search::new(parts.clone(), Pred::True).unwrap().order(keys).unwrap().bounded(10, Arc::new(Never)).take(10).map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&top), want[..10]);
                }
            }
        }
    }

    #[test]
    fn numeric_any_kinds() {
        // unconstrained numeric is a column kind of its own, scalar or multi; only a range of
        // ranges is refused with the schema
        let s = schema(&[(K::NumericAny, false), (K::NumericAny, true), (K::Range(Box::new(K::NumericAny)), false)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        let mut b = Builder::new(o).unwrap();
        let mut o = BuildOptions::default();
        o.schema = Some(schema(&[(K::Range(Box::new(K::Range(Box::new(K::Int)))), false)]));
        assert!(Builder::new(o).is_err(), "a range of ranges could not be read back");
        let one = Value::Numeric(Decimal::Finite { digits: 15, scale: 1 });
        let wide = Value::numeric_from_text(&format!("1{}.5", "0".repeat(60)), None).unwrap();
        assert!(matches!(wide, Value::WideNumeric(_)));
        let arr = Value::Multi(Cow::Owned(vec![one.clone(), Value::Null, wide.clone()]));
        let r = Value::Range(Box::new(bitbm25::RangeValue { lower: one.clone(), upper: wide.clone(), flags: Default::default() }));
        b.add_row(1, &[None], &[one.clone(), arr, r.clone()]).unwrap();
        b.add_row(2, &[None], &[wide, Value::Null, Value::Null]).unwrap();
        assert!(b.add_row(3, &[None], &[Value::Null, Value::Null, one]).is_err(), "a bare numeric in a numrange column is refused");
        assert!(b.add_row(3, &[None], &[r, Value::Null, Value::Null]).is_err(), "a range in a numeric column is refused");
        // a display scale is never negative, nor past Postgres's 16383
        let neg_wide = Value::numeric_from_text(&format!("1{}", "0".repeat(60)), Some(-5)).unwrap();
        assert!(matches!(neg_wide, Value::WideNumeric(_)));
        for v in [Value::Numeric(Decimal::Finite { digits: 1, scale: -2 }), Value::Numeric(Decimal::Finite { digits: 1, scale: 16_384 }), neg_wide] {
            assert!(b.add_row(4, &[None], &[v.clone(), Value::Null, Value::Null]).is_err(), "{v:?}");
            assert!(b.add_row(4, &[None], &[Value::Null, Value::Multi(Cow::Owned(vec![v.clone()])), Value::Null]).is_err(), "{v:?}");
        }
        b.add_row(4, &[None], &[Value::Numeric(Decimal::Finite { digits: 1, scale: 16_383 }), Value::Null, Value::Null]).unwrap();
        b.finish().unwrap().verify_deep().unwrap();
    }
}

mod filters {
    use super::*;
    use bitbm25::{ArrayOp, CmpOp, Filter, Query, RangeFlags, RangeOp, RangeTest, RangeValue, Weighting};

    fn multi(v: &[Option<i64>]) -> Value<'static> {
        Value::Multi(Cow::Owned(v.iter().map(|x| x.map_or(Value::Null, Value::Int)).collect()))
    }

    /// TRUE, FALSE or UNKNOWN per row, from the engine: rows `p` holds and rows `NOT p` holds.
    fn truths(parts: &[Part], p: &Filter) -> Vec<(u64, Option<bool>)> {
        let ids = |pred: Pred| -> Vec<u64> { Search::new(parts.to_vec(), pred).unwrap().cursor().map(|r| r.unwrap().0).collect() };
        let (t, f) = (ids(Pred::Filter(p.clone())), ids(Pred::Not(Box::new(Pred::Filter(p.clone())))));
        let all = ids(Pred::True);
        all.into_iter().map(|id| (id, if t.contains(&id) { Some(true) } else if f.contains(&id) { Some(false) } else { None })).collect()
    }

    fn check(s: &Schema, rows: &[Row], f: Filter, want: &[Option<bool>]) {
        let parts = vec![build_rows(s, rows)];
        let got: Vec<Option<bool>> = truths(&parts, &f).into_iter().map(|x| x.1).collect();
        assert_eq!(got, want, "{f:?}");
        // the oracle agrees
        let t: Vec<u64> = oracle::search(rows, s, &Pred::Filter(f.clone()), &[]).into_iter().map(|x| x.0).collect();
        let n: Vec<u64> = oracle::search(rows, s, &Pred::Not(Box::new(Pred::Filter(f.clone()))), &[]).into_iter().map(|x| x.0).collect();
        let o: Vec<Option<bool>> = rows.iter().map(|r| if t.contains(&r.id) { Some(true) } else if n.contains(&r.id) { Some(false) } else { None }).collect();
        assert_eq!(o, want, "oracle: {f:?}");
    }

    fn rows_of(values: Vec<Value<'static>>) -> Vec<Row> {
        values.into_iter().enumerate().map(|(i, v)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v], excluded: false }).collect()
    }

    #[test]
    fn array_filters_table() {
        let s = schema(&[(K::Int, true)]);
        // NULL, '{}', '{NULL}', '{1,2}', '{1,NULL}', '{2,2,3}'
        let rows = rows_of(vec![Value::Null, multi(&[]), multi(&[None]), multi(&[Some(1), Some(2)]), multi(&[Some(1), None]), multi(&[Some(2), Some(2), Some(3)])]);
        let (t, f, u) = (Some(true), Some(false), None);
        check(&s, &rows, Filter::ArrayAll { col: 0, op: CmpOp::Gt, value: Value::Int(0) }, &[u, t, u, t, u, t]);
        check(&s, &rows, Filter::ArrayAll { col: 0, op: CmpOp::Gt, value: Value::Int(1) }, &[u, t, u, f, f, t]);
        check(&s, &rows, Filter::ArrayAll { col: 0, op: CmpOp::Gt, value: Value::Null }, &[u, t, u, u, u, u]);
        let op = |op: ArrayOp, v: Option<&[Option<i64>]>| Filter::ArrayOp { col: 0, op, values: v.map(|v| v.iter().map(|x| x.map_or(Value::Null, Value::Int)).collect()) };
        check(&s, &rows, op(ArrayOp::Contains, Some(&[Some(1), None])), &[u, f, f, f, f, f]);
        check(&s, &rows, op(ArrayOp::Contains, Some(&[Some(2)])), &[u, f, f, t, f, t]);
        check(&s, &rows, op(ArrayOp::Contains, Some(&[])), &[u, t, t, t, t, t]);
        check(&s, &rows, op(ArrayOp::ContainedBy, Some(&[Some(1), Some(2), Some(3)])), &[u, t, f, t, f, t]);
        check(&s, &rows, op(ArrayOp::Equals, Some(&[Some(1), Some(2)])), &[u, f, f, t, f, f]);
        check(&s, &rows, op(ArrayOp::Equals, Some(&[Some(1), None])), &[u, f, f, f, t, f]);
        check(&s, &rows, op(ArrayOp::Equals, Some(&[None])), &[u, f, t, f, f, f]);
        check(&s, &rows, op(ArrayOp::Equals, Some(&[])), &[u, t, f, f, f, f]);
        for o in [ArrayOp::Contains, ArrayOp::ContainedBy, ArrayOp::Equals] {
            check(&s, &rows, op(o, None), &[u, u, u, u, u, u]);
        }
        // a range operator other than && on an array column is refused
        let parts = vec![build_rows(&s, &rows)];
        let bad = Pred::Filter(Filter::RangeOp { col: 0, op: RangeOp::Contains, value: multi(&[Some(1)]) });
        assert!(Search::new(parts.clone(), bad).is_err());
        let bad = Pred::Filter(Filter::ArrayOp { col: 0, op: ArrayOp::Equals, values: Some(vec![Value::Float(1.0)]) });
        assert!(Search::new(parts, bad).is_err());
    }

    fn r(lo: Option<i64>, hi: Option<i64>, li: bool, ui: bool) -> Value<'static> {
        Value::Range(Box::new(RangeValue { lower: lo.map_or(Value::Null, Value::Int), upper: hi.map_or(Value::Null, Value::Int), flags: RangeFlags { lower_inc: li, upper_inc: ui, lower_inf: lo.is_none(), upper_inf: hi.is_none(), empty: false } }))
    }

    fn empty() -> Value<'static> {
        Value::Range(Box::new(RangeValue { lower: Value::Null, upper: Value::Null, flags: RangeFlags { empty: true, ..Default::default() } }))
    }

    #[test]
    fn range_filters_table() {
        let s = schema(&[(K::Range(Box::new(K::Int)), false)]);
        // NULL, empty, [1,3), [3,5), (-inf,3), [5,+inf)
        let rows = rows_of(vec![Value::Null, empty(), r(Some(1), Some(3), true, false), r(Some(3), Some(5), true, false), r(None, Some(3), false, false), r(Some(5), None, true, false)]);
        let (t, f, u) = (Some(true), Some(false), None);
        let op = |op: RangeOp, v: Value<'static>| Filter::RangeOp { col: 0, op, value: v };
        let c = r(Some(3), Some(5), true, false);
        check(&s, &rows, op(RangeOp::Left, c.clone()), &[u, f, t, f, t, f]);
        check(&s, &rows, op(RangeOp::Right, c.clone()), &[u, f, f, f, f, t]);
        check(&s, &rows, op(RangeOp::NotRight, c.clone()), &[u, f, t, t, t, f]);
        check(&s, &rows, op(RangeOp::NotLeft, c.clone()), &[u, f, f, t, f, t]);
        check(&s, &rows, op(RangeOp::Adjacent, c.clone()), &[u, f, t, f, t, t]);
        check(&s, &rows, op(RangeOp::Left, empty()), &[u, f, f, f, f, f]);
        check(&s, &rows, op(RangeOp::Left, Value::Null), &[u, u, u, u, u, u]);
        check(&s, &rows, Filter::RangeTest { col: 0, test: RangeTest::IsEmpty }, &[u, t, f, f, f, f]);
        check(&s, &rows, Filter::RangeTest { col: 0, test: RangeTest::LowerInf }, &[u, f, f, f, t, f]);
        check(&s, &rows, Filter::RangeTest { col: 0, test: RangeTest::UpperInf }, &[u, f, f, f, f, t]);
        check(&s, &rows, Filter::RangeBound { col: 0, upper: false, op: CmpOp::Lt, value: Value::Int(3) }, &[u, u, t, f, u, f]);
        check(&s, &rows, Filter::RangeBound { col: 0, upper: true, op: CmpOp::Eq, value: Value::Int(3) }, &[u, u, t, f, t, u]);
        // range = and < by range_cmp, through Cmp
        check(&s, &rows, Filter::Cmp { col: 0, op: CmpOp::Lt, value: c.clone() }, &[u, t, t, f, t, f]);
        check(&s, &rows, Filter::Cmp { col: 0, op: CmpOp::Eq, value: c }, &[u, f, f, t, f, f]);
        // an element constant is not a range comparison
        let parts = vec![build_rows(&s, &rows)];
        assert!(Search::new(parts, Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(3) })).is_err());
        // numrange: adjacency across scales
        let n = |d: i128, sc: i16| Value::Numeric(Decimal::Finite { digits: d, scale: sc });
        let nr = |a: Value<'static>, b: Value<'static>| Value::Range(Box::new(RangeValue { lower: a, upper: b, flags: RangeFlags { lower_inc: true, ..Default::default() } }));
        let s = schema(&[(K::Range(Box::new(K::NumericAny)), false)]);
        let rows = rows_of(vec![nr(n(10, 1), n(20, 1)), nr(n(5, 1), n(10, 1))]);
        check(&s, &rows, op(RangeOp::Adjacent, nr(n(200, 2), n(3, 0))), &[t, f]);
        check(&s, &rows, op(RangeOp::Adjacent, nr(n(0, 0), n(100, 2))), &[t, f]);
    }

    /// Random new filters (and 0a's) under NOT, AND and OR with term leaves: the engine equals
    /// the oracle.
    #[test]
    fn new_filters_equal_oracle() {
        let s = schema(&[(K::Int, true), (K::Keyword, true), (K::Range(Box::new(K::Int)), false), (K::Range(Box::new(K::NumericAny)), false), (K::Float, true)]);
        let rows = oracle::random_rows(9, &s, 2_500);
        let parts: Vec<Part> = rows.chunks(900).map(|c| build_rows(&s, c)).collect();
        let pool: Vec<Vec<Value<'static>>> = (0..s.columns.len()).map(|c| {
            let mut vals: Vec<Value<'static>> = Vec::new();
            for r in &rows {
                match &r.values[c] {
                    Value::Multi(els) => vals.extend(els.iter().cloned()),
                    v => vals.push(v.clone()),
                }
            }
            vals
        }).collect();
        let mut x = 0x9e3779b97f4a7c15u64;
        let mut next = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        let ops = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
        let mut matched = 0;
        for seed in 0..300 {
            let gen = |next: &mut dyn FnMut() -> u64| -> Pred {
                let col = (next() % s.columns.len() as u64) as u16;
                let pick = |next: &mut dyn FnMut() -> u64| { let p = &pool[col as usize]; p[(next() % p.len() as u64) as usize].clone() };
                let op = ops[(next() % 6) as usize];
                Pred::Filter(match col {
                    0 | 1 | 4 => match next() % 3 {
                        0 => Filter::ArrayAll { col, op, value: pick(next) },
                        _ => {
                            let k = next() % 4;
                            let values = if next() % 15 == 0 { None } else { Some((0..k).map(|_| pick(next)).collect()) };
                            Filter::ArrayOp { col, op: [ArrayOp::Contains, ArrayOp::ContainedBy, ArrayOp::Equals][(next() % 3) as usize], values }
                        }
                    },
                    _ => match next() % 4 {
                        0 => Filter::RangeOp { col, op: [RangeOp::Left, RangeOp::Right, RangeOp::NotRight, RangeOp::NotLeft, RangeOp::Adjacent][(next() % 5) as usize], value: pick(next) },
                        1 => Filter::RangeTest { col, test: [RangeTest::IsEmpty, RangeTest::LowerInf, RangeTest::UpperInf][(next() % 3) as usize] },
                        2 => {
                            let b = match pick(next) { Value::Range(r) if !r.flags.empty && !r.flags.lower_inf => r.lower.clone(), _ => Value::Null };
                            Filter::RangeBound { col, upper: next() % 2 == 0, op, value: b }
                        }
                        _ => Filter::Cmp { col, op, value: pick(next) },
                    },
                })
            };
            let a = gen(&mut next);
            let b = gen(&mut next);
            let leaf = Pred::Leaf { field: 0, query: Query::Term(format!("t{}", next() % 6)), weight: Weighting::Bm25 };
            let p = match seed % 5 {
                0 => a,
                1 => Pred::Not(Box::new(a)),
                2 => Pred::And(vec![a, Pred::Not(Box::new(b))]),
                3 => Pred::Or(vec![Pred::Not(Box::new(a)), b]),
                _ => Pred::And(vec![leaf, Pred::Or(vec![a, b])]),
            };
            let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
            let mut want: Vec<u64> = oracle::search(&live, &s, &p, &[]).into_iter().map(|x| x.0).collect();
            want.sort();
            let mut got: Vec<u64> = Search::new(parts.clone(), p.clone()).unwrap().cursor().map(|r| r.unwrap().0).collect();
            got.sort();
            assert_eq!(got, want, "seed {seed}: {p:?}");
            matched += !want.is_empty() as usize;
        }
        assert!(matched > 100, "only {matched} predicates match anything");
    }
}

mod groups {
    use super::*;
    use bitbm25::{agg_reference_by, diagnostic, Agg, AggOutput, AllVisible, CmpOp, Diagnostic, Filter, GroupKey, Query, Visibility, Weighting};

    pub(crate) fn all_kinds() -> Schema {
        schema(&[
            (K::Int, false),
            (K::Float, false),
            (K::Numeric { scale: 2 }, false),
            (K::Bool, false),
            (K::Uuid, false),
            (K::Date, false),
            (K::Timestamp, false),
            (K::Keyword, false),
            (K::Int, true),
            (K::Keyword, true),
            (K::Range(Box::new(K::Int)), false),
            (K::Range(Box::new(K::NumericAny)), false),
        ])
    }

    /// Outputs compared by their Debug form: NaN equals NaN, -0.0 differs from 0.0.
    pub(crate) fn same(a: &AggOutput, b: &AggOutput) -> bool {
        format!("{a:?}") == format!("{b:?}")
    }

    pub(crate) fn rand(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    pub(crate) fn random_pred(next: &mut dyn FnMut() -> u64) -> Pred {
        let leaf = |query| Pred::Leaf { field: 0, query, weight: Weighting::Bm25 };
        let over = |value| Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: Value::Int(value) });
        // (the later ones leave many a block candidates and no match)
        let term = |x: u64| Query::Term(format!("t{x}"));
        match next() % 8 {
            0 => Pred::True,
            1 => leaf(term(next() % 5)),
            2 => over(0),
            3 => Pred::Not(Box::new(Pred::Filter(Filter::IsNull(7)))),
            4 => Pred::And(vec![leaf(term(next() % 30)), over(2_900)]),
            5 => leaf(Query::Phrase(vec![format!("t{}", next() % 30), format!("t{}", next() % 30)])),
            6 => Pred::And(vec![leaf(Query::Or(vec![term(next() % 30), term(next() % 30)])), Pred::Not(Box::new(over(-1_900)))]),
            _ => leaf(term(20 + next() % 10)),
        }
    }

    /// Filters, NOT and OR over leaves, counted while the last of three segments has hidden rows and
    /// after the host is asked about the other two as wholes.
    #[test]
    fn repeated_counts_with_hidden_rows_equal_reference() {
        struct Host {
            hidden: std::collections::BTreeSet<u64>,
            whole: Vec<std::ops::RangeInclusive<u64>>,
            approved: usize, // whole segments said true to
        }
        impl Visibility for Host {
            fn all_visible(&mut self, r: std::ops::RangeInclusive<u64>) -> bool {
                let yes = self.hidden.range(r.clone()).next().is_none();
                self.approved += (yes && self.whole.contains(&r)) as usize;
                yes
            }
            fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
                Ok(ids.iter().filter(|id| !self.hidden.contains(id)).count() as u64)
            }
        }
        let s = all_kinds();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        for data in 0..4 {
            let rows = oracle::random_rows(300 + data, &s, 1_800);
            let parts: Vec<Part> = rows.chunks(600).map(|c| build_rows(&s, c)).collect();
            let mut host = Host {
                hidden: rows[1_200..].iter().filter(|r| r.id % 7 == 0).map(|r| r.id).collect(),
                whole: rows.chunks(600).map(|c| c[0].id..=c[599].id).collect(),
                approved: 0,
            };
            let seen: Vec<Row> = rows.iter().filter(|r| !host.hidden.contains(&r.id)).cloned().collect();
            let check = |p: &Pred, host: &mut Host| {
                let want = agg_reference_by(&seen, &s, p, &[Agg::Count(None)], &[]).unwrap().groups[0].rows;
                assert_eq!(Search::new(parts.clone(), p.clone()).unwrap().count(host).unwrap(), want, "{p:?}");
            };
            for seed in 0..60 {
                check(&oracle::random_pred(seed, &s, &vocab), &mut host);
            }
            for _ in 0..3 {
                check(&Pred::True, &mut host); // reads every id left in, until each segment's range is made
            }
            let before = host.approved;
            for seed in 0..60 {
                check(&oracle::random_pred(seed, &s, &vocab), &mut host);
            }
            assert!(host.approved >= before + 60, "whole segments said true to: {before}, then {}", host.approved);
        }
    }

    #[test]
    fn group_by_many_keys_equal_reference() {
        let s = all_kinds();
        let n = s.columns.len() as u64;
        for seed in 0..40 {
            let rows = oracle::random_rows(100 + seed, &s, 1_500);
            let parts: Vec<Part> = rows.chunks(600).map(|c| build_rows(&s, c)).collect();
            let mut next = rand(seed);
            let p = random_pred(&mut next);
            let nkeys = [0usize, 1, 3, 5][(seed % 4) as usize];
            let keys: Vec<GroupKey> = (0..nkeys).map(|_| GroupKey::Column((next() % n) as u16)).collect();
            let mut aggs = vec![Agg::Count(None), Agg::Count(Some((next() % n) as u16))];
            for c in [0u16, 1, 2] {
                aggs.extend([Agg::Sum(c), Agg::Avg(c), Agg::Min(c), Agg::Max(c)]);
            }
            aggs.push(Agg::Min(7));
            let got = Search::new(parts.clone(), p.clone()).unwrap().aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let want = agg_reference_by(&rows, &s, &p, &aggs, &keys).unwrap();
            assert!(same(&got, &want), "seed {seed} keys {keys:?}\n got {got:?}\nwant {want:?}");
        }
    }

    #[test]
    fn aggregate_is_aggregate_by() {
        let s = all_kinds();
        let rows = oracle::random_rows(1, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        let search = Search::new(parts, Pred::True).unwrap();
        for c in 0..s.columns.len() as u16 {
            let aggs = [Agg::Count(None), Agg::Count(Some(c))];
            let a = search.aggregate(&aggs, &[c], &mut AllVisible).unwrap();
            let b = search.aggregate_by(&aggs, &[GroupKey::Column(c)], usize::MAX, &mut AllVisible).unwrap();
            assert!(same(&a, &b), "column {c}");
        }
    }

    #[test]
    fn budget_refuses_before_output() {
        let s = schema(&[(K::Int, false)]);
        let rows: Vec<Row> = (0..10_000).map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![Value::Int(i as i64)], excluded: false }).collect();
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        let e = search.aggregate_by(&[Agg::Count(None)], &[GroupKey::Column(0)], 64 << 10, &mut AllVisible).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::OutOfMemory);
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })), "{e:?}");
        assert_eq!(search.aggregate_by(&[Agg::Count(None)], &[GroupKey::Column(0)], 64 << 20, &mut AllVisible).unwrap().groups.len(), 10_000);
    }

    #[test]
    fn subtract_matches_whole_key_tuple() {
        let s = schema(&[(K::Int, false), (K::Int, false)]);
        let row = |id: u64, a: i64, b: i64| Row { id, texts: vec![Some(vec!["x".into()])], values: vec![Value::Int(a), Value::Int(b)], excluded: false };
        let rows = vec![row(1, 1, 1), row(2, 1, 2), row(3, 1, 2)];
        let all = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        let keys = [GroupKey::Column(0), GroupKey::Column(1)];
        let mut out = all.aggregate_by(&[Agg::Count(None)], &keys, usize::MAX, &mut AllVisible).unwrap();
        let gone = Search::new(vec![build_rows(&s, &rows[2..])], Pred::True).unwrap().aggregate_by(&[Agg::Count(None)], &keys, usize::MAX, &mut AllVisible).unwrap();
        out.subtract(&gone).unwrap();
        let counts: Vec<(Vec<Value>, u64)> = out.groups.iter().map(|g| (g.key.clone(), g.rows)).collect();
        assert_eq!(counts, vec![(vec![Value::Int(1), Value::Int(1)], 1), (vec![Value::Int(1), Value::Int(2)], 1)]);
    }

    /// Visible: odd ids. `all_visible` refuses every range, so every row goes through `visible`.
    struct Odd;
    impl Visibility for Odd {
        fn all_visible(&mut self, _: std::ops::RangeInclusive<u64>) -> bool {
            false
        }
        fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
            Ok(ids.iter().filter(|i| *i % 2 == 1).count() as u64)
        }
        fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> std::io::Result<()> {
            out.clear();
            out.extend(ids.iter().map(|i| i % 2 == 1));
            Ok(())
        }
    }

    #[test]
    fn visibility_path_equals_reference() {
        let s = all_kinds();
        let rows = oracle::random_rows(77, &s, 2_000);
        let parts: Vec<Part> = rows.chunks(700).map(|c| build_rows(&s, c)).collect();
        let keys = [GroupKey::Column(7), GroupKey::Column(9)];
        let aggs = [Agg::Count(None), Agg::Sum(0), Agg::Max(1)];
        let got = Search::new(parts, Pred::True).unwrap().aggregate_by(&aggs, &keys, usize::MAX, &mut Odd).unwrap();
        let odd: Vec<Row> = rows.iter().filter(|r| r.id % 2 == 1).cloned().collect();
        let want = agg_reference_by(&odd, &s, &Pred::True, &aggs, &keys).unwrap();
        assert!(same(&got, &want));
    }
}

mod keys {
    use super::groups::{rand, same};
    use super::*;
    use bitbm25::{agg_reference_by, diagnostic, Agg, AllVisible, Diagnostic, GroupKey, IntWidth, TruncUnit, Visibility};

    fn rows(seed: u64, n: usize) -> (Schema, Vec<Row>) {
        let s = schema(&[(K::Timestamp, false), (K::Float, false), (K::Int, false), (K::TimestampTz, false)]);
        let mut next = rand(seed);
        let rows = (0..n as u64)
            .map(|i| {
                let t = (next() as i64 >> 8) % 4_000_000_000_000_000;
                let f = [-7.5, 0.0, -0.0, 3.25, 1e10, f64::INFINITY][(next() % 6) as usize];
                let int = (next() % 2_000) as i64 - 1_000;
                let v = |x: Value<'static>, next: &mut dyn FnMut() -> u64| if next() % 9 == 0 { Value::Null } else { x };
                Row { id: i * 2 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v(Value::Time(t), &mut next), v(Value::Float(f), &mut next), v(Value::Int(int), &mut next), v(Value::Time(t / 3), &mut next)], excluded: next() % 11 == 0 }
            })
            .collect();
        (s, rows)
    }

    #[test]
    fn expression_keys_equal_reference() {
        let (s, rows) = rows(5, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        let search = Search::new(parts, Pred::True).unwrap();
        let units = [TruncUnit::Microseconds, TruncUnit::Milliseconds, TruncUnit::Second, TruncUnit::Minute, TruncUnit::Hour, TruncUnit::Day, TruncUnit::Week, TruncUnit::Month, TruncUnit::Quarter, TruncUnit::Year, TruncUnit::Decade, TruncUnit::Century, TruncUnit::Millennium];
        let mut keys: Vec<Vec<GroupKey>> = units.iter().map(|&unit| vec![GroupKey::DateTrunc { col: 0, unit }]).collect();
        keys.extend([
            vec![GroupKey::DateBin { col: 0, stride_us: 86_400_000_000 * 3 + 7, origin_us: -5 }, GroupKey::ToDate(0)],
            vec![GroupKey::DateBin { col: 3, stride_us: 3_600_000_000, origin_us: 0 }],
            vec![GroupKey::WidthBucket { col: 1, low: -10.0, high: 10.0, count: 4 }, GroupKey::WidthBucket { col: 2, low: 500.0, high: -500.0, count: 7 }],
            vec![GroupKey::FloorDiv { col: 1, sub: Some(0.5), div: 2.0, scale_back: true }, GroupKey::FloorDiv { col: 2, sub: None, div: 100.0, scale_back: false }],
            vec![GroupKey::IntDiv { col: 2, sub: Some(3), div: 7, width: IntWidth::I4 }],
            vec![GroupKey::Coalesce(Box::new(GroupKey::IntDiv { col: 2, sub: None, div: 100, width: IntWidth::I8 }), Value::Int(-1)), GroupKey::Coalesce(Box::new(GroupKey::Column(1)), Value::Float(0.5))],
        ]);
        let aggs = [Agg::Count(None), Agg::Sum(2), Agg::Min(1)];
        for k in keys {
            let got = search.aggregate_by(&aggs, &k, usize::MAX, &mut AllVisible).unwrap();
            let want = agg_reference_by(&rows, &s, &Pred::True, &aggs, &k).unwrap();
            assert!(same(&got, &want), "{k:?}");
            assert!(got.groups.len() > 1, "{k:?}");
        }
        // kinds that don't fit are refused
        let e = search.aggregate_by(&aggs, &[GroupKey::DateTrunc { col: 3, unit: TruncUnit::Day }], usize::MAX, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "group-key-unsupported", .. })));
    }

    /// Visible: rows other than id 2. `all_visible` refuses blocks holding it.
    struct Hide2;
    impl Visibility for Hide2 {
        fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
            !ids.contains(&2)
        }
        fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
            Ok(ids.iter().filter(|i| **i != 2).count() as u64)
        }
        fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> std::io::Result<()> {
            out.clear();
            out.extend(ids.iter().map(|i| *i != 2));
            Ok(())
        }
    }

    #[test]
    fn invisible_rows_never_raise() {
        let s = schema(&[(K::Int, false)]);
        let rows: Vec<Row> = (1..200u64).map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![Value::Int(if i == 2 { i32::MIN as i64 } else { i as i64 })], excluded: false }).collect();
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        let key = [GroupKey::IntDiv { col: 0, sub: None, div: -1, width: IntWidth::I4 }];
        let out = search.aggregate_by(&[Agg::Count(None)], &key, usize::MAX, &mut Hide2).unwrap();
        assert_eq!(out.groups.len(), 198);
        let e = search.aggregate_by(&[Agg::Count(None)], &key, usize::MAX, &mut AllVisible).unwrap_err();
        match diagnostic(&e) {
            Some(Diagnostic::Refused { id: "pushed-expression-error", values, .. }) => assert_eq!(values[..], [("cause", "integer-out-of-range".to_string()), ("function", "int4div".to_string())]),
            d => panic!("{d:?}"),
        }
    }
}

mod aggs {
    use super::groups::{all_kinds, rand, random_pred, same};
    use super::*;
    use bitbm25::{agg_reference_by, Agg, AggState, AllVisible, BigSum, CmpOp, Filter, GroupKey, Query, Sum, Weighting};

    fn one_col(kind: K, multi: bool, vals: Vec<Value<'static>>) -> Search {
        let s = schema(&[(kind, multi)]);
        let rows: Vec<Row> = vals.into_iter().enumerate().map(|(i, v)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v], excluded: false }).collect();
        Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap()
    }

    fn state(s: &Search, a: Agg) -> AggState {
        s.aggregate_by(&[a], &[], usize::MAX, &mut AllVisible).unwrap().groups[0].states[0].clone()
    }

    #[test]
    fn new_aggregates_equal_reference() {
        let s = all_kinds();
        let n = s.columns.len() as u64;
        let mut matched = 0;
        for seed in 0..40u64 {
            let rows = oracle::random_rows(200 + seed, &s, 1_200);
            let parts: Vec<Part> = rows.chunks(500).map(|c| build_rows(&s, c)).collect();
            let mut next = rand(seed);
            let p = random_pred(&mut next);
            let keys: Vec<GroupKey> = (0..[0, 1, 3][(seed % 3) as usize]).map(|_| GroupKey::Column((next() % n) as u16)).collect();
            let filt = match seed % 3 {
                0 => Pred::Filter(Filter::Cmp { col: 2, op: CmpOp::Lt, value: Value::Numeric(Decimal::Finite { digits: 2500, scale: 2 }) }),
                1 => Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: Weighting::Bm25 },
                _ => Pred::Or(vec![Pred::Not(Box::new(Pred::Filter(Filter::IsNull(3)))), Pred::Leaf { field: 0, query: Query::Term("t2".into()), weight: Weighting::Bm25 }]),
            };
            let mut aggs = vec![];
            for c in 0..8u16 {
                aggs.push(Agg::CountDistinct(c));
            }
            for c in [0u16, 1, 2] {
                aggs.extend([Agg::SumDistinct(c), Agg::AvgDistinct(c)]);
            }
            aggs.extend([Agg::BoolAnd(3), Agg::BoolOr(3), Agg::Moments(0), Agg::Moments(2)]);
            for c in [0u16, 3, 4, 5, 6, 7, 8, 9] {
                aggs.push(Agg::Facet(c));
            }
            aggs.extend([Agg::Filtered(Box::new(Agg::Count(None)), filt.clone()), Agg::Filtered(Box::new(Agg::Sum(0)), filt.clone()), Agg::Filtered(Box::new(Agg::Facet(9)), filt.clone()), Agg::Filtered(Box::new(Agg::Filtered(Box::new(Agg::CountDistinct(7)), filt)), Pred::Filter(Filter::IsNull(1)))]);
            let got = Search::new(parts, p.clone()).unwrap().aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let want = agg_reference_by(&rows, &s, &p, &aggs, &keys).unwrap();
            assert!(same(&got, &want), "seed {seed} keys {keys:?}\n got {got:?}\nwant {want:?}");
            matched += got.groups.iter().filter(|g| g.rows > 0).count();
        }
        assert!(matched > 40);
    }

    #[test]
    fn distinct_canonical() {
        let f = one_col(K::Float, false, [f64::NAN, -f64::NAN, -0.0, 0.0, 1.0, 1.0].into_iter().map(Value::Float).chain([Value::Null]).collect());
        let st = state(&f, Agg::CountDistinct(0));
        assert_eq!((st.count, st.distinct), (3, Some(3)));
        let st = state(&f, Agg::SumDistinct(0));
        assert!(matches!(st.sum, Some(Sum::Float(x)) if x.is_nan()));
        let num = one_col(K::Numeric { scale: 2 }, false, vec![Value::Numeric(Decimal::Finite { digits: 100, scale: 2 }), Value::Numeric(Decimal::Finite { digits: 100, scale: 2 }), Value::Numeric(Decimal::Finite { digits: 250, scale: 2 })]);
        let st = state(&num, Agg::SumDistinct(0));
        assert_eq!((st.count, st.distinct), (2, Some(2)));
        assert_eq!(st.sum, Some(Sum::Exact(BigSum { negative: false, magnitude: vec![0x01, 0x5e], scale: 2, fixed_scale: true, ..Default::default() })));
    }

    #[test]
    fn moments_exact() {
        let m = one_col(K::Int, false, vec![Value::Int(i64::MAX), Value::Int(i64::MAX), Value::Int(-1), Value::Null]);
        let st = state(&m, Agg::Moments(0));
        assert_eq!(st.count, 3);
        let (sx, sxx) = st.moments.unwrap();
        let big = |x: u128| x.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect::<Vec<u8>>();
        assert_eq!(sx, Sum::Exact(BigSum { magnitude: big(2 * i64::MAX as u128 - 1), fixed_scale: true, ..Default::default() }));
        // 2·(2^63 − 1)² + 1
        let sq: u128 = 2 * (i64::MAX as u128) * (i64::MAX as u128) + 1;
        assert_eq!(sxx, Sum::Exact(BigSum { magnitude: big(sq), fixed_scale: true, ..Default::default() }));
        let n = one_col(K::Numeric { scale: 2 }, false, vec![Value::Numeric(Decimal::Finite { digits: -150, scale: 2 }), Value::Numeric(Decimal::NaN)]);
        let (sx, sxx) = state(&n, Agg::Moments(0)).moments.unwrap();
        assert_eq!(sx, Sum::Exact(BigSum { negative: true, magnitude: vec![150], scale: 2, nan: 1, fixed_scale: true, ..Default::default() }));
        assert_eq!(sxx, Sum::Exact(BigSum { negative: false, magnitude: vec![0x57, 0xe4], scale: 4, nan: 1, fixed_scale: true, ..Default::default() }));
    }

    #[test]
    fn facet_buckets() {
        let kw = |xs: &[Option<&str>]| Value::Multi(Cow::Owned(xs.iter().map(|x| x.map_or(Value::Null, |x| Value::Keyword(Cow::Owned(x.as_bytes().to_vec())))).collect()));
        let k = |x: &str| Value::Keyword(Cow::Owned(x.as_bytes().to_vec()));
        let f = one_col(K::Keyword, true, vec![kw(&[Some("a"), Some("a"), Some("b")]), kw(&[Some("a")]), Value::Null, kw(&[]), kw(&[None])]);
        let st = state(&f, Agg::Facet(0));
        assert_eq!(st.buckets, vec![(k("a"), 2), (k("b"), 1), (Value::Null, 1)]);
        assert_eq!(st.count, 4);
    }

    #[test]
    fn subtract_rules() {
        let s = schema(&[(K::Keyword, false), (K::Bool, false)]);
        let k = |x: &str| Value::Keyword(Cow::Owned(x.as_bytes().to_vec()));
        let rows: Vec<Row> = ["a", "a", "b"].iter().enumerate().map(|(i, x)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![k(x), Value::Bool(i == 0)], excluded: false }).collect();
        let run = |rows: &[Row], a: &[Agg]| Search::new(vec![build_rows(&s, rows)], Pred::True).unwrap().aggregate_by(a, &[], usize::MAX, &mut AllVisible).unwrap();
        let mut all = run(&rows, &[Agg::Count(None), Agg::Facet(0)]);
        all.subtract(&run(&rows[2..], &[Agg::Count(None), Agg::Facet(0)])).unwrap();
        assert_eq!(all.groups[0].states[1].buckets, vec![(k("a"), 2)]);
        for a in [Agg::CountDistinct(0), Agg::Moments(1), Agg::BoolAnd(1)] {
            if matches!(a, Agg::Moments(_)) {
                continue; // a bool column has no moments; see moments_exact
            }
            let mut x = run(&rows, &[a.clone()]);
            assert_eq!(x.subtract(&run(&rows[2..], &[a.clone()])).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{a:?}");
        }
    }

    #[test]
    fn bool_and_or() {
        let b = one_col(K::Bool, false, vec![Value::Null, Value::Null]);
        let st = state(&b, Agg::BoolAnd(0));
        assert_eq!((st.count, st.bools), (0, None));
        let b = one_col(K::Bool, false, vec![Value::Bool(true), Value::Null, Value::Bool(true)]);
        assert_eq!(state(&b, Agg::BoolOr(0)).bools, Some((true, false)));
    }

    #[test]
    fn unsupported_inputs_are_refused() {
        let f = one_col(K::Float, false, vec![Value::Float(1.0)]);
        for a in [Agg::Moments(0), Agg::BoolAnd(0), Agg::Facet(0)] {
            let e = f.aggregate_by(&[a.clone()], &[], usize::MAX, &mut AllVisible).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::Unsupported, "{a:?}");
        }
    }
}

mod ordered {
    use super::groups::{all_kinds, rand, same};
    use super::*;
    use bitbm25::{agg_reference_by, diagnostic, Agg, AggState, AllVisible, Diagnostic, GroupKey, Query, Weighting};

    fn one_col(kind: K, vals: Vec<Value<'static>>) -> Search {
        let s = schema(&[(kind, false)]);
        let rows: Vec<Row> = vals.into_iter().enumerate().map(|(i, v)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v], excluded: false }).collect();
        Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap()
    }

    fn state(s: &Search, a: Agg) -> std::io::Result<AggState> {
        s.aggregate_by(&[a], &[], usize::MAX, &mut AllVisible).map(|o| o.groups[0].states[0].clone())
    }

    #[test]
    fn percentile_cont_matches_postgres() {
        let s = one_col(K::Int, [4, 1, 3, 2].map(Value::Int).into_iter().chain([Value::Null]).collect());
        let st = state(&s, Agg::Percentile { col: 0, fractions: vec![0.5, 0.0, 1.0, 0.25], cont: true }).unwrap();
        assert_eq!(st.percentiles, [2.5, 1.0, 4.0, 1.75].map(Value::Float).to_vec());
        let st = state(&s, Agg::Percentile { col: 0, fractions: vec![0.5, 0.0, 0.25, 0.26, 1.0], cont: false }).unwrap();
        assert_eq!(st.percentiles, [2, 1, 1, 2, 4].map(Value::Int).to_vec());
        // NaN sorts last; numerics go through float8
        let f = one_col(K::Float, vec![Value::Float(f64::NAN), Value::Float(1.0)]);
        assert!(matches!(state(&f, Agg::Percentile { col: 0, fractions: vec![1.0], cont: true }).unwrap().percentiles[0], Value::Float(x) if x.is_nan()));
        let n = one_col(K::Numeric { scale: 2 }, vec![Value::Numeric(Decimal::Finite { digits: 10, scale: 2 }), Value::Numeric(Decimal::Finite { digits: 30, scale: 2 })]);
        assert_eq!(state(&n, Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }).unwrap().percentiles, vec![Value::Float(0.1 + 0.5 * (0.3 - 0.1))]);
        // a fraction out of range fails a group with inputs; a group without is empty
        let e = state(&s, Agg::Percentile { col: 0, fractions: vec![1.5], cont: true }).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "pushed-expression-error", .. })));
        assert!(state(&s, Agg::Percentile { col: 0, fractions: vec![f64::NAN], cont: false }).is_err());
        let empty = one_col(K::Int, vec![Value::Null]);
        assert_eq!(state(&empty, Agg::Percentile { col: 0, fractions: vec![1.5], cont: true }).unwrap().percentiles, vec![]);
    }

    #[test]
    fn ordered_aggregates_equal_reference() {
        let s = all_kinds();
        for seed in 0..25u64 {
            let rows = oracle::random_rows(300 + seed, &s, 1_000);
            let parts: Vec<Part> = rows.chunks(400).map(|c| build_rows(&s, c)).collect();
            let mut next = rand(seed);
            let keys: Vec<GroupKey> = (0..(seed % 3)).map(|_| GroupKey::Column([3u16, 7, 9][(next() % 3) as usize])).collect();
            let fr: Vec<f64> = (0..3).map(|_| (next() % 101) as f64 / 100.0).collect();
            let mut aggs = vec![];
            for c in [0u16, 1, 2] {
                aggs.push(Agg::Percentile { col: c, fractions: fr.clone(), cont: true });
            }
            for c in [0u16, 1, 2, 3, 4, 5, 6, 7, 10] {
                aggs.push(Agg::Percentile { col: c, fractions: fr.clone(), cont: false });
            }
            let k = |col: u16, desc: bool, nulls_first: bool| SortKey::Column { col, desc, nulls_first };
            aggs.extend([
                Agg::Collect { col: 7, order: vec![k(0, true, true), k(1, false, false)], limit: None },
                Agg::Collect { col: 9, order: vec![k(7, false, true)], limit: Some(3) },
                Agg::Collect { col: 1, order: vec![], limit: Some(0) },
                Agg::Collect { col: 10, order: vec![k(10, true, false)], limit: Some(1) },
            ]);
            let got = Search::new(parts, Pred::True).unwrap().aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let want = agg_reference_by(&rows, &s, &Pred::True, &aggs, &keys).unwrap();
            assert!(same(&got, &want), "seed {seed}\n got {got:?}\nwant {want:?}");
        }
    }

    /// Top hits by score: each group's best 3 by the engine's own scores (the cursor's), id
    /// ascending among equal scores.
    #[test]
    fn collect_by_score_is_the_cursors_order() {
        let s = all_kinds();
        let rows = oracle::random_rows(5, &s, 2_000);
        let parts: Vec<Part> = rows.chunks(700).map(|c| build_rows(&s, c)).collect();
        let p = Pred::Or(vec![Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: Weighting::Bm25 }, Pred::Leaf { field: 0, query: Query::Term("t3".into()), weight: Weighting::Bm25 }]);
        let search = Search::new(parts.clone(), p.clone()).unwrap();
        let out = search.aggregate_by(&[Agg::Collect { col: 0, order: vec![SortKey::Score], limit: Some(3) }], &[GroupKey::Column(3)], usize::MAX, &mut AllVisible).unwrap();
        let ranked: Vec<(u64, f32)> = Search::new(parts, p).unwrap().cursor().map(|r| r.unwrap()).collect();
        let by_id: std::collections::HashMap<u64, &Row> = rows.iter().map(|r| (r.id, r)).collect();
        for g in &out.groups {
            let want: Vec<Value> = ranked.iter().filter(|(id, _)| { let k = &by_id[id].values[3]; format!("{k:?}") == format!("{:?}", g.key[0]) }).take(3).map(|(id, _)| by_id[id].values[0].clone()).collect();
            assert_eq!(g.states[0].values, want, "group {:?}", g.key);
        }
        assert!(out.groups.len() >= 2);
    }

    #[test]
    fn percentile_budget() {
        let rows: Vec<Value<'static>> = (0..100_000).map(Value::Int).collect();
        let s = one_col(K::Int, rows);
        let e = s.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }], &[], 256 << 10, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })));
        let e = s.aggregate_by(&[Agg::Collect { col: 0, order: vec![], limit: None }], &[], 256 << 10, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })));
        // a limited collect holds at most twice its limit, and is charged for no more
        let top = s.aggregate_by(&[Agg::Collect { col: 0, order: vec![SortKey::Column { col: 0, desc: true, nulls_first: false }], limit: Some(5) }], &[], 64 << 10, &mut AllVisible).unwrap();
        assert_eq!(top.groups[0].states[0].values, (99_995..100_000).rev().map(Value::Int).collect::<Vec<_>>());
        assert!(s.aggregate_by(&[Agg::Collect { col: 0, order: vec![], limit: Some(usize::MAX) }], &[], 64 << 10, &mut AllVisible).is_err());
    }
}

mod encoded {
    use super::groups::rand;
    use super::*;
    use bitbm25::{force_plain_columns, ArrayOp, CmpOp, Filter};

    fn kinds() -> Schema {
        schema(&[(K::Int, false), (K::Float, false), (K::Numeric { scale: 2 }, false), (K::Date, false), (K::Timestamp, false), (K::Keyword, false), (K::Int, true), (K::Keyword, true), (K::Float, true)])
    }

    /// Rows whose columns encode (no numeric specials): values drawn from a small domain with
    /// the kinds' edges, off-grid and both zeros.
    fn rows(seed: u64, n: usize) -> Vec<Row> {
        let mut next = rand(seed);
        let ints = [i64::MIN, -1000, -3, 0, 7, 1000, 1_000_000, i64::MAX];
        let floats = [f64::NEG_INFINITY, -2.5, -0.0, 0.0, 0.5, 1e300, f64::INFINITY, f64::NAN];
        let kws: [&[u8]; 7] = [b"", b"a", b"ab", b"b", b"red", b"\xff", b"\xff\xff"];
        (0..n as u64)
            .map(|i| {
                let mut pick = |k: usize| (next() % k as u64) as usize;
                let null = |v: Value<'static>, p: &mut dyn FnMut(usize) -> usize| if p(10) == 0 { Value::Null } else { v };
                let int = ints[pick(8)];
                let values = vec![
                    null(Value::Int(int), &mut pick),
                    null(Value::Float(floats[pick(8)]), &mut pick),
                    null(Value::Numeric(Decimal::Finite { digits: [-500i128, 0, 25, 99_999][pick(4)], scale: 2 }), &mut pick),
                    null(Value::Date([i32::MIN, -5, 0, 9000, i32::MAX][pick(5)]), &mut pick),
                    null(Value::Time(int / 7), &mut pick),
                    null(Value::Keyword(Cow::Owned(kws[pick(7)].to_vec())), &mut pick),
                    null(Value::Multi(Cow::Owned((0..pick(4)).map(|_| if pick(8) == 0 { Value::Null } else { Value::Int(ints[pick(8)]) }).collect())), &mut pick),
                    null(Value::Multi(Cow::Owned((0..pick(4)).map(|_| if pick(8) == 0 { Value::Null } else { Value::Keyword(Cow::Owned(kws[pick(7)].to_vec())) }).collect())), &mut pick),
                    null(Value::Multi(Cow::Owned((0..pick(3)).map(|_| Value::Float(floats[pick(8)])).collect())), &mut pick),
                ];
                Row { id: i * 3 + 1, texts: vec![Some(vec![format!("t{}", i % 4)])], values, excluded: i % 13 == 0 }
            })
            .collect()
    }

    fn constants(c: u16) -> Vec<Value<'static>> {
        match c {
            0 | 6 => [i64::MIN, -1001, -3, 0, 1, 7, 999_999, i64::MAX].map(Value::Int).to_vec(),
            1 | 8 => [f64::NEG_INFINITY, -2.5, -0.0, 0.0, 0.25, 1e300, f64::INFINITY, f64::NAN].map(Value::Float).to_vec(),
            2 => [-501i128, -500, 0, 26, 99_999, 100_000].map(|d| Value::Numeric(Decimal::Finite { digits: d, scale: 2 })).to_vec(),
            3 => [i32::MIN, -6, 0, 8999, i32::MAX].map(Value::Date).to_vec(),
            4 => [i64::MIN, -143, 0, 1, i64::MAX / 7].map(Value::Time).to_vec(),
            _ => [&b""[..], b"a", b"aa", b"b", b"m", b"red", b"\xff", b"\xff\xff\xff"].map(|k| Value::Keyword(Cow::Owned(k.to_vec()))).to_vec(),
        }
    }

    fn filters() -> Vec<Filter> {
        let ops = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
        let mut out = Vec::new();
        for c in 0..9u16 {
            let cs = constants(c);
            out.push(Filter::IsNull(c));
            for v in &cs {
                for op in ops {
                    out.push(Filter::Cmp { col: c, op, value: v.clone() });
                    if c >= 6 {
                        out.push(Filter::ArrayAll { col: c, op, value: v.clone() });
                    }
                }
            }
            out.push(Filter::In { col: c, values: cs[1..3].to_vec() });
            for op in ops {
                out.push(Filter::Cmp { col: c, op, value: Value::Null });
            }
            out.push(Filter::In { col: c, values: vec![cs[2].clone(), Value::Null] });
            if c >= 6 {
                out.push(Filter::ArrayOp { col: c, op: ArrayOp::Contains, values: Some(cs[1..3].to_vec()) });
                out.push(Filter::RangeOp { col: c, op: bitbm25::RangeOp::Overlaps, value: Value::Multi(Cow::Owned(cs[1..4].to_vec())) });
                out.push(Filter::RangeOp { col: c, op: bitbm25::RangeOp::Overlaps, value: Value::Multi(Cow::Owned(vec![cs[0].clone(), Value::Null])) });
                out.push(Filter::In { col: c, values: vec![Value::Null] });
            }
            if c == 5 || c == 7 {
                for p in [&b""[..], b"a", b"a\xff", b"r", b"\xff", b"\xff\xff\xff", b"zz"] {
                    out.push(Filter::Prefix { col: c, prefix: p.to_vec() });
                }
            }
        }
        out
    }

    fn parts(rows: &[Row], plain: bool) -> Vec<Part> {
        force_plain_columns(plain);
        let p = rows.chunks(rows.len() / 3 + 1).map(|c| build_rows(&kinds(), c)).collect();
        force_plain_columns(false);
        p
    }

    #[test]
    fn encoded_filters_equal_plain() {
        let rows = rows(3, 2_000);
        let (enc, plain) = (parts(&rows, false), parts(&rows, true));
        let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
        let ids = |ps: &[Part], p: Pred| -> Vec<u64> { let mut v: Vec<u64> = Search::new(ps.to_vec(), p).unwrap().cursor().map(|r| r.unwrap().0).collect(); v.sort(); v };
        let leaf = |w: &str| Pred::Leaf { field: 0, query: bitbm25::Query::Term(w.into()), weight: bitbm25::Weighting::Bm25 };
        for f in filters() {
            // alone (whole blocks), and beside a leaf (the fused path: a few candidate rows a block)
            for p in [Pred::Filter(f.clone()), Pred::Not(Box::new(Pred::Filter(f.clone()))), Pred::And(vec![leaf("t1"), Pred::Filter(f.clone())]), Pred::And(vec![leaf("t3"), Pred::Not(Box::new(Pred::Filter(f.clone())))])] {
                let (a, b) = (ids(&enc, p.clone()), ids(&plain, p.clone()));
                assert_eq!(a, b, "{p:?}");
                let mut want: Vec<u64> = oracle::search(&live, &kinds(), &p, &[]).into_iter().map(|x| x.0).collect();
                want.sort();
                assert_eq!(a, want, "oracle: {p:?}");
                let top = |ps: &[Part]| -> Vec<(u64, u32)> { Search::new(ps.to_vec(), p.clone()).unwrap().top_k(10).unwrap().into_iter().map(|(i, s)| (i, s.to_bits())).collect() };
                assert_eq!(top(&enc), top(&plain), "top 10: {p:?}");
            }
        }
        // column orders equal, both directions and NULL placements
        for c in 0..6u16 {
            for (desc, nulls_first) in [(false, false), (true, true), (true, false)] {
                let k = vec![SortKey::Column { col: c, desc, nulls_first }];
                let order = |ps: &[Part]| -> Vec<u64> { Search::new(ps.to_vec(), Pred::True).unwrap().order(k.clone()).unwrap().cursor().map(|r| r.unwrap().0).collect() };
                assert_eq!(order(&enc), order(&plain), "{k:?}");
            }
        }
    }

    /// A keyword a dictionary of one part lacks: every comparison still equals PLAIN.
    #[test]
    fn dict_constants_absent_from_a_segment() {
        let s = schema(&[(K::Keyword, false)]);
        let kw = |x: &str| Value::Keyword(Cow::Owned(x.as_bytes().to_vec()));
        let rows: Vec<Row> = (0..600u64).map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![kw(["a", "c", "q", "z"][(i % 4) as usize])], excluded: false }).collect();
        let mut later = rows.clone();
        later.iter_mut().skip(300).for_each(|r| if r.id % 4 == 1 { r.values[0] = kw("m") });
        let build = |plain: bool| { force_plain_columns(plain); let p = vec![build_rows(&s, &later[..300]), build_rows(&s, &later[300..])]; force_plain_columns(false); p };
        let (enc, plain) = (build(false), build(true));
        let ids = |ps: &[Part], f: Filter| -> Vec<u64> { let mut v: Vec<u64> = Search::new(ps.to_vec(), Pred::Filter(f)).unwrap().cursor().map(|r| r.unwrap().0).collect(); v.sort(); v };
        for f in [
            Filter::Cmp { col: 0, op: CmpOp::Eq, value: kw("m") },
            Filter::Cmp { col: 0, op: CmpOp::Lt, value: kw("m") },
            Filter::Cmp { col: 0, op: CmpOp::Gt, value: kw("m") },
            Filter::Cmp { col: 0, op: CmpOp::Ne, value: kw("m") },
            Filter::In { col: 0, values: vec![kw("m"), kw("zz")] },
            Filter::Prefix { col: 0, prefix: b"m".to_vec() },
        ] {
            assert_eq!(ids(&enc, f.clone()), ids(&plain, f.clone()), "{f:?}");
        }
    }
}

/// Codex round 3 on the built code.
mod review {
    use super::groups::same;
    use super::*;
    use bitbm25::{agg_reference_by, diagnostic, Agg, AllVisible, CmpOp, Diagnostic, Filter, GroupKey, IntWidth};

    fn one_col(kind: K, vals: Vec<Value<'static>>) -> (Schema, Vec<Row>, Search) {
        let s = schema(&[(kind, false)]);
        let rows: Vec<Row> = vals.into_iter().enumerate().map(|(i, v)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v], excluded: false }).collect();
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        (s, rows, search)
    }

    #[test]
    fn nested_coalesce_is_postgres() {
        let (s, rows, search) = one_col(K::Int, vec![Value::Null, Value::Int(7)]);
        // coalesce(coalesce(c, 1), 2): 1 for the NULL row, never 2
        let k = GroupKey::Coalesce(Box::new(GroupKey::Coalesce(Box::new(GroupKey::Column(0)), Value::Int(1))), Value::Int(2));
        let out = search.aggregate_by(&[Agg::Count(None)], &[k.clone()], usize::MAX, &mut AllVisible).unwrap();
        let keys: Vec<Value> = out.groups.iter().map(|g| g.key[0].clone()).collect();
        assert_eq!(keys, vec![Value::Int(1), Value::Int(7)]);
        assert!(same(&out, &agg_reference_by(&rows, &s, &Pred::True, &[Agg::Count(None)], &[k]).unwrap()));
        // an outer constant of another kind than the inner key's output is refused
        let bad = GroupKey::Coalesce(Box::new(GroupKey::Coalesce(Box::new(GroupKey::IntDiv { col: 0, sub: None, div: 2, width: IntWidth::I8 }), Value::Int(1))), Value::Float(2.0));
        assert!(search.aggregate_by(&[Agg::Count(None)], &[bad], usize::MAX, &mut AllVisible).is_err());
    }

    #[test]
    fn ordered_states_never_subtract_and_facets_reorder() {
        let (_, _, search) = one_col(K::Int, (0..10).map(Value::Int).collect());
        for a in [Agg::Percentile { col: 0, fractions: vec![0.5], cont: false }, Agg::Collect { col: 0, order: vec![], limit: None }] {
            let mut x = search.aggregate_by(&[a.clone()], &[], usize::MAX, &mut AllVisible).unwrap();
            let y = x.clone();
            assert!(x.subtract(&y).is_err(), "{a:?}");
        }
        let kw = |x: &str| Value::Keyword(Cow::Owned(x.as_bytes().to_vec()));
        let s = schema(&[(K::Keyword, false)]);
        let rows: Vec<Row> = ["a", "a", "a", "b", "b"].iter().enumerate().map(|(i, x)| Row { id: i as u64, texts: vec![Some(vec!["x".into()])], values: vec![kw(x)], excluded: false }).collect();
        let run = |rs: &[Row]| Search::new(vec![build_rows(&s, rs)], Pred::True).unwrap().aggregate_by(&[Agg::Facet(0)], &[], usize::MAX, &mut AllVisible).unwrap();
        let mut all = run(&rows);
        all.subtract(&run(&rows[..2])).unwrap();
        assert_eq!(all.groups[0].states[0].buckets, vec![(kw("b"), 2), (kw("a"), 1)]);
    }

    #[test]
    fn numeric_percentiles_raise_float8_range_errors() {
        let dec = |d: i128, sc: i16| Value::Numeric(Decimal::Finite { digits: d, scale: sc });
        for v in [dec(1, -1000), dec(1, 1000)] {
            let (_, _, search) = one_col(K::Numeric { scale: if v == dec(1, -1000) { -1000 } else { 1000 } }, vec![v]);
            let e = search.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }], &[], usize::MAX, &mut AllVisible).unwrap_err();
            assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "pushed-expression-error", .. })), "{e:?}");
        }
    }

    #[test]
    fn deep_wrappers_are_refused() {
        let (_, _, search) = one_col(K::Int, vec![Value::Int(1)]);
        let mut a = Agg::Count(None);
        for _ in 0..10_000 {
            a = Agg::Filtered(Box::new(a), Pred::True);
        }
        let e = search.aggregate_by(&[a], &[], usize::MAX, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "query-too-deep", .. })));
        let mut k = GroupKey::Column(0);
        for _ in 0..10_000 {
            k = GroupKey::Coalesce(Box::new(k), Value::Int(0));
        }
        assert!(search.aggregate_by(&[Agg::Count(None)], &[k], usize::MAX, &mut AllVisible).is_err());
        let mut p = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: Value::Int(0) });
        for _ in 0..10_000 {
            p = Pred::Not(Box::new(p));
        }
        let e = search.aggregate_by(&[Agg::Filtered(Box::new(Agg::Count(None)), p)], &[], usize::MAX, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "query-too-deep", .. })));
    }

    #[test]
    fn huge_fraction_lists_are_charged() {
        let (_, _, search) = one_col(K::Int, vec![Value::Int(1)]);
        let e = search.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5; 1_000_000], cont: true }], &[], 1 << 20, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })));
    }
}

/// Security review: count(DISTINCT) and facets under a FILTER count only the rows it holds TRUE,
/// over DICT and PLAIN columns alike.
mod filtered_codes {
    use super::groups::same;
    use super::*;
    use bitbm25::{agg_reference_by, force_plain_columns, Agg, AllVisible, CmpOp, Filter, GroupKey};

    #[test]
    fn filters_gate_code_counts() {
        let s = schema(&[(K::Keyword, false), (K::Keyword, true), (K::Int, false)]);
        let kw = |x: String| Value::Keyword(Cow::Owned(x.into_bytes()));
        let rows: Vec<Row> = (0..3_000u64)
            .map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![kw(format!("k{}", i % 13)), Value::Multi(Cow::Owned(vec![kw(format!("t{}", i % 7)), kw(format!("t{}", i % 5))])), Value::Int(i as i64 % 10)], excluded: false })
            .collect();
        let only = Pred::Filter(Filter::Cmp { col: 2, op: CmpOp::Lt, value: Value::Int(3) });
        let aggs = [Agg::Filtered(Box::new(Agg::CountDistinct(0)), only.clone()), Agg::Filtered(Box::new(Agg::Facet(1)), only.clone()), Agg::Filtered(Box::new(Agg::Facet(0)), only), Agg::CountDistinct(0)];
        let want = agg_reference_by(&rows, &s, &Pred::True, &aggs, &[GroupKey::Column(2)]).unwrap();
        for plain in [false, true] {
            force_plain_columns(plain);
            let part = build_rows(&s, &rows);
            force_plain_columns(false);
            let got = Search::new(vec![part], Pred::True).unwrap().aggregate_by(&aggs, &[GroupKey::Column(2)], usize::MAX, &mut AllVisible).unwrap();
            assert!(same(&got, &want), "plain {plain}\n got {got:?}\nwant {want:?}");
            // groups the FILTER excludes count nothing
            assert!(got.groups.iter().filter(|g| matches!(g.key[0], Value::Int(k) if k >= 3)).all(|g| g.states[0].distinct == Some(0) && g.states[1].buckets.is_empty()));
        }
    }
}

mod zero_fields {
    use super::*;
    use bitbm25::{agg_reference_by, Agg, AllVisible, Filter, GroupKey, Merge, Query, Segment, Weighting};

    struct Aligned(Vec<u64>, usize);
    impl AsRef<[u8]> for Aligned {
        fn as_ref(&self) -> &[u8] {
            // SAFETY: the words hold at least .1 bytes
            unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
        }
    }

    pub(super) fn written(s: &Schema, rows: &[Row]) -> Vec<u8> {
        let mut out = Vec::new();
        builder_of(s, rows).write_to(&mut out).unwrap();
        out
    }

    /// A segment read back from its bytes (word-aligned, as a host maps them).
    pub(super) fn reopen(bytes: &[u8]) -> Segment {
        Segment::from_bytes(Arc::new(Aligned(bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect(), bytes.len()))).unwrap()
    }

    #[test]
    fn zero_field_segments() {
        // a jsonb-only index before its first path: no text field, no column; then the path
        // brings one text field and one keyword column
        let none = Schema::new(SchemaId { base: 7, paths: 0 }, vec![], vec![]);
        // positions and k1/b of its own, which a part without the field has none of
        let mut f = FieldSpec::new(Analyzer::whitespace());
        (f.positions, f.params) = (true, bitbm25::Params { k1: 2.0, b: 0.5 });
        let s = Schema::new(SchemaId { base: 7, paths: 1 }, vec![f], vec![ColumnSpec::new(K::Keyword, false)]);
        let row = |id, text: Option<&str>, kw: Option<&str>| Row { id, texts: vec![text.map(|t| vec![t.to_string()])], values: vec![kw.map_or(Value::Null, |k| Value::Keyword(Cow::Owned(k.as_bytes().to_vec())))], excluded: false };
        let rows: Vec<Row> = (1..=5).map(|id| row(id, None, None)).chain([row(6, Some("a b"), Some("x")), row(7, Some("a"), Some("y")), row(8, Some("c"), None)]).collect();
        let bytes = written(&none, &rows[..5]);
        let seg = reopen(&bytes);
        seg.verify().unwrap();
        seg.verify_deep().unwrap();
        assert_eq!((seg.info().rows, seg.info().fields, seg.info().columns, seg.info().order_field), (5, 0, 0, None));
        let parts = vec![Part::new(seg, None), build_rows(&s, &rows[5..])];
        let sc = Arc::new(s.clone());
        let found = |p: Pred| -> Vec<u64> {
            let mut v: Vec<u64> = Search::in_schema(sc.clone(), parts.clone(), p).unwrap().cursor().map(|r| r.unwrap().0).collect();
            v.sort_unstable();
            v
        };
        let is_null = || Pred::Filter(Filter::IsNull(0));
        let leaf = || Pred::Leaf { field: 0, query: Query::Term("a".into()), weight: Weighting::Bm25 };
        assert_eq!(found(is_null()), [1, 2, 3, 4, 5, 8]);
        assert_eq!(found(Pred::Not(Box::new(is_null()))), [6, 7]);
        assert_eq!(found(leaf()), [6, 7]);
        for p in [Pred::True, is_null(), Pred::Not(Box::new(is_null())), leaf()] {
            let search = Search::in_schema(sc.clone(), parts.clone(), p.clone()).unwrap();
            assert_eq!(search.count(&mut AllVisible).unwrap(), oracle::search(&rows, &s, &p, &[]).len() as u64, "{p:?}");
            let (aggs, keys) = ([Agg::Count(None), Agg::Count(Some(0))], [GroupKey::Column(0)]);
            let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let want = agg_reference_by(&rows, &s, &p, &aggs, &keys).unwrap();
            assert_eq!(format!("{got:?}"), format!("{want:?}"), "{p:?}");
        }
        // merged under the schema: byte for byte a fresh build of the same rows
        let mut merged = Vec::new();
        Merge::in_schema(sc.clone(), parts.clone()).unwrap().write_to(&mut merged).unwrap();
        assert!(merged == written(&s, &rows), "the merge differs from a fresh build");
    }
}

/// Task 17: unconstrained numerics (`NumericAny`) as columns of their own, scalar and multi:
/// narrow and wide values at display scales 0 to 451, the specials, the edges of i128, NULLs.
mod numeric_any {
    use super::groups::same;
    use super::zero_fields::{reopen, written};
    use super::*;
    use bitbm25::{agg_reference_by, diagnostic, Agg, AggState, AllVisible, ArrayOp, BigSum, CmpOp, Diagnostic, Filter, GroupKey, Query, RangeOp, Sum, Weighting};

    fn num(t: &str) -> Value<'static> {
        Value::numeric_from_text(t, None).unwrap_or_else(|| panic!("{t}"))
    }

    const P127: &str = "170141183460469231731687303715884105728"; // 2^127

    fn z(n: usize) -> String {
        "0".repeat(n)
    }

    /// The values' texts, each with whether it casts to float8 (`percentile_cont`'s input).
    fn texts() -> Vec<(String, bool)> {
        let mut v: Vec<(String, bool)> = ["1.0", "1.00", "1.5", "-2.25", "3", "0", "NaN", "Infinity", "-Infinity", "170141183460469231731687303715884105727", P127, "-170141183460469231731687303715884105728", "-170141183460469231731687303715884105729"].iter().map(|t| (t.to_string(), true)).collect();
        v.push((format!("-{}.5", "9".repeat(60)), true));
        v.extend([format!("1{}", z(400)), format!("0.{}1", z(399)), format!("-0.{}1{}1", z(399), z(50)), "9".repeat(1000)].map(|t| (t, false)));
        v
    }

    /// Two blocks of narrow values alone, then every value mixed; arrays of up to three of them.
    fn rows() -> Vec<Row> {
        let vals: Vec<(Value<'static>, bool)> = texts().iter().map(|(t, f)| (num(t), *f)).collect();
        let n = vals.len() as u64;
        (0..420u64)
            .map(|i| {
                let (v, floats) = match i {
                    _ if i % 9 == 4 => (Value::Null, true),
                    _ if i < 128 => vals[(i % 6) as usize].clone(),
                    _ => vals[(i * 7 % n) as usize].clone(),
                };
                let arr = match i % 13 {
                    0 => Value::Null,
                    k => Value::Multi(Cow::Owned((0..k % 4).map(|j| if (i + j) % 10 == 0 { Value::Null } else { vals[((i * 3 + j * 5) % n) as usize].0.clone() }).collect())),
                };
                Row { id: i + 1, texts: vec![Some(vec![format!("t{}", i % 3)])], values: vec![v, arr, Value::Int((i % 3) as i64), Value::Bool(floats)], excluded: i % 17 == 5 }
            })
            .collect()
    }

    fn sorted(mut v: Vec<u64>) -> Vec<u64> {
        v.sort_unstable();
        v
    }

    #[test]
    fn numeric_any_columns() {
        // narrow wherever an i128 holds the digits at the display scale
        let wide = |t: &str| matches!(num(t), Value::WideNumeric(_));
        let edges = ["170141183460469231731687303715884105727", P127, "-170141183460469231731687303715884105728", "-170141183460469231731687303715884105729"];
        assert_eq!(edges.map(wide), [false, true, false, true]);
        assert_eq!([format!("1{}", z(400)), format!("0.{}1", z(399)), format!("-0.{}1{}1", z(399), z(50)), "9".repeat(1000)].map(|t| wide(&t)), [true, false, true, true]);
        let s = schema(&[(K::NumericAny, false), (K::NumericAny, true), (K::Int, false), (K::Bool, false)]);
        let rows = rows();
        let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
        let parts: Vec<Part> = rows.chunks(150).map(|c| build_rows(&s, c)).collect();
        // one segment written, read back and checked
        let seg = reopen(&written(&s, &rows));
        seg.verify().unwrap();
        seg.verify_deep().unwrap();
        let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
        let one = vec![Part::new(seg, Some(ex))];

        // filters: every comparison, IN, the array operators, under NOT
        let consts: Vec<Value<'static>> = ["1.5", "1.50", "1", "0", "-2.25", P127, "-170141183460469231731687303715884105729", "170141183460469231731687303715884105727", &*format!("1{}", z(400)), &*format!("0.{}1", z(399)), &*"9".repeat(1000), "NaN", "Infinity", "-Infinity", &*format!("1.{}1", z(50))].iter().map(|t| num(t)).chain([Value::Null]).collect();
        let mut filters = vec![Filter::IsNull(0), Filter::IsNull(1)];
        for c in &consts {
            for op in [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
                filters.extend([Filter::Cmp { col: 0, op, value: c.clone() }, Filter::Cmp { col: 1, op, value: c.clone() }, Filter::ArrayAll { col: 1, op, value: c.clone() }]);
            }
        }
        for k in 0..consts.len() {
            let list: Vec<Value<'static>> = (0..3).map(|j| consts[(k + j * 5) % consts.len()].clone()).collect();
            filters.extend([Filter::In { col: 0, values: list.clone() }, Filter::In { col: 1, values: list.clone() }]);
            let vals: Vec<Value<'static>> = list.into_iter().filter(|v| *v != Value::Null).collect();
            for op in [ArrayOp::Contains, ArrayOp::ContainedBy, ArrayOp::Equals] {
                filters.push(Filter::ArrayOp { col: 1, op, values: Some(vals.clone()) });
            }
            filters.push(Filter::RangeOp { col: 1, op: RangeOp::Overlaps, value: Value::Multi(Cow::Owned(vals)) });
        }
        let mut matched = 0;
        for f in &filters {
            for p in [Pred::Filter(f.clone()), Pred::Not(Box::new(Pred::Filter(f.clone())))] {
                let want = sorted(oracle::search(&live, &s, &p, &[]).into_iter().map(|x| x.0).collect());
                for ps in [&parts, &one] {
                    let search = Search::new(ps.clone(), p.clone()).unwrap();
                    assert_eq!(sorted(search.clone().cursor().map(|r| r.unwrap().0).collect()), want, "{p:?}");
                    assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
                }
                matched += !want.is_empty() as usize;
            }
        }
        assert!(matched > filters.len(), "only {matched} predicates match anything");

        // ORDER BY the column, alone and after another key, whole and bounded
        for (desc, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let key = SortKey::Column { col: 0, desc, nulls_first };
            for keys in [vec![key], vec![SortKey::Column { col: 2, desc: false, nulls_first: false }, key]] {
                let want: Vec<u64> = oracle::search(&live, &s, &Pred::True, &keys).into_iter().map(|x| x.0).collect();
                for ps in [&parts, &one] {
                    let got: Vec<(u64, f32)> = Search::new(ps.clone(), Pred::True).unwrap().order(keys.clone()).unwrap().cursor().map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&got), want, "{keys:?}");
                    let top: Vec<(u64, f32)> = Search::new(ps.clone(), Pred::True).unwrap().order(keys.clone()).unwrap().bounded(10, Arc::new(Never)).take(10).map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&top), want[..10], "{keys:?}");
                }
            }
        }

        // aggregates and keys over the columns
        let floats = Pred::Filter(Filter::Cmp { col: 3, op: CmpOp::Eq, value: Value::Bool(true) });
        let fr = vec![0.0, 0.3, 0.5, 0.99, 1.0];
        let by = |col: u16, desc: bool| SortKey::Column { col, desc, nulls_first: false };
        let aggs = vec![
            Agg::Count(None),
            Agg::Count(Some(0)),
            Agg::Count(Some(1)),
            Agg::Sum(0),
            Agg::Avg(0),
            Agg::SumDistinct(0),
            Agg::AvgDistinct(0),
            Agg::CountDistinct(0),
            Agg::Moments(0),
            Agg::Min(0),
            Agg::Max(0),
            Agg::Percentile { col: 0, fractions: fr.clone(), cont: false },
            Agg::Filtered(Box::new(Agg::Percentile { col: 0, fractions: fr, cont: true }), floats.clone()),
            Agg::Filtered(Box::new(Agg::Moments(0)), floats),
            Agg::Collect { col: 0, order: vec![by(0, true)], limit: Some(7) },
            Agg::Collect { col: 1, order: vec![by(0, false)], limit: None },
        ];
        let preds = [Pred::True, Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: Weighting::Bm25 }, Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: num("1.0") })];
        let keysets = [vec![], vec![GroupKey::Column(2)], vec![GroupKey::Column(0)], vec![GroupKey::Column(1)], vec![GroupKey::Column(2), GroupKey::Column(0)], vec![GroupKey::Coalesce(Box::new(GroupKey::Column(0)), num("-1.50"))]];
        for p in &preds {
            for keys in &keysets {
                let want = agg_reference_by(&rows, &s, p, &aggs, keys).unwrap();
                for ps in [&parts, &one] {
                    let got = Search::new(ps.clone(), p.clone()).unwrap().aggregate_by(&aggs, keys, usize::MAX, &mut AllVisible).unwrap();
                    assert!(same(&got, &want), "{p:?} {keys:?}\n got {got:?}\nwant {want:?}");
                }
            }
        }
    }

    fn one_col(kind: K, vals: Vec<Value<'static>>) -> (Schema, Vec<Row>, Search) {
        let s = schema(&[(kind, false)]);
        let rows: Vec<Row> = vals.into_iter().enumerate().map(|(i, v)| Row { id: i as u64 + 1, texts: vec![Some(vec!["x".into()])], values: vec![v], excluded: false }).collect();
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        (s, rows, search)
    }

    fn any_col(texts: &[&str]) -> (Schema, Vec<Row>, Search) {
        one_col(K::NumericAny, texts.iter().map(|t| num(t)).collect())
    }

    fn states(c: &(Schema, Vec<Row>, Search), aggs: &[Agg]) -> Vec<AggState> {
        let got = c.2.aggregate_by(aggs, &[], usize::MAX, &mut AllVisible).unwrap();
        assert!(same(&got, &agg_reference_by(&c.1, &c.0, &Pred::True, aggs, &[]).unwrap()));
        got.groups[0].states.clone()
    }

    /// A decimal integer's big-endian bytes, no leading zeros.
    fn magnitude(digits: &str) -> Vec<u8> {
        let mut m: Vec<u8> = Vec::new();
        for d in digits.bytes() {
            let mut carry = (d - b'0') as u32;
            for b in m.iter_mut().rev() {
                let x = *b as u32 * 10 + carry;
                (*b, carry) = (x as u8, x >> 8);
            }
            if carry > 0 {
                m.insert(0, carry as u8);
            }
        }
        m
    }

    #[test]
    fn running_scale_sums() {
        // the sum's display scale is the largest of its inputs', as Postgres's
        let c = any_col(&["1.5", "2.25", "3"]);
        let st = states(&c, &[Agg::Sum(0), Agg::Avg(0), Agg::SumDistinct(0)]);
        let want = Sum::Exact(BigSum { negative: false, magnitude: magnitude("675"), scale: 2, fixed_scale: false, ..Default::default() });
        assert!(st.iter().all(|s| s.sum == Some(want.clone())), "{st:?}");
        // removing rows could lower that scale: such sums don't subtract
        let mut all = c.2.aggregate_by(&[Agg::Sum(0)], &[], usize::MAX, &mut AllVisible).unwrap();
        let gone = any_col(&["2.25"]).2.aggregate_by(&[Agg::Sum(0)], &[], usize::MAX, &mut AllVisible).unwrap();
        assert_eq!(all.subtract(&gone).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        // a wide value raises the scale of what came before; specials alone leave scale 0
        let c = any_col(&["1.5", &*format!("1{}.125", z(50)), "-0.5"]);
        let st = states(&c, &[Agg::Sum(0)]);
        assert_eq!(st[0].sum, Some(Sum::Exact(BigSum { magnitude: magnitude(&format!("1{}1125", z(49))), scale: 3, ..Default::default() })));
        let st = states(&any_col(&["NaN", "Infinity"]), &[Agg::Sum(0)]);
        assert_eq!(st[0].sum, Some(Sum::Exact(BigSum { scale: 0, nan: 1, pos_inf: 1, ..Default::default() })));
    }

    #[test]
    fn float_sums_carry_their_range() {
        // a host checks Postgres's float overflow rules (float8pl, float8_accum) against the
        // inputs' range: min and max in Postgres's order, -Infinity < finite < Infinity < NaN
        let f = |xs: &[f64]| one_col(K::Float, xs.iter().map(|&x| Value::Float(x)).collect());
        let range = |st: &AggState| format!("{:?} {:?}", st.min, st.max);
        for st in states(&f(&[1e200, -1e200, 3.0, 0.0]), &[Agg::Sum(0), Agg::Avg(0), Agg::SumDistinct(0), Agg::AvgDistinct(0)]) {
            assert_eq!(range(&st), "Some(Float(-1e200)) Some(Float(1e200))");
        }
        let st = states(&f(&[1.0, f64::INFINITY, f64::NEG_INFINITY]), &[Agg::Avg(0)]);
        assert_eq!(range(&st[0]), "Some(Float(-inf)) Some(Float(inf))");
        let st = states(&f(&[1.0, f64::NAN]), &[Agg::Sum(0)]);
        assert_eq!(range(&st[0]), "Some(Float(1.0)) Some(Float(NaN))");
        let st = states(&f(&[f64::INFINITY]), &[Agg::Sum(0)]);
        assert_eq!(range(&st[0]), "Some(Float(inf)) Some(Float(inf))");
    }

    #[test]
    fn moments_at_mixed_scales() {
        // Σx at the largest display scale (2), Σx² at twice it; Postgres's maxScaleCount, the
        // finite inputs at the largest scale
        let st = states(&any_col(&["1.5", "2.25", "1.00", "NaN"]), &[Agg::Moments(0)]);
        let (sx, sxx) = st[0].moments.clone().unwrap();
        assert_eq!(sx, Sum::Exact(BigSum { magnitude: magnitude("475"), scale: 2, nan: 1, ..Default::default() }));
        assert_eq!(sxx, Sum::Exact(BigSum { magnitude: magnitude("83125"), scale: 4, nan: 1, ..Default::default() }));
        assert_eq!(st[0].max_scale_count, 2);
        // a wide value, then a narrow one at a larger scale
        let st = states(&any_col(&[&*format!("-1{}", z(45)), "0.125", "0.5"]), &[Agg::Moments(0)]);
        let (sx, sxx) = st[0].moments.clone().unwrap();
        assert_eq!(sx, Sum::Exact(BigSum { negative: true, magnitude: magnitude(&format!("99999{}375", "9".repeat(40))), scale: 3, ..Default::default() }));
        assert_eq!(sxx, Sum::Exact(BigSum { magnitude: magnitude(&format!("1{}265625", z(90))), scale: 6, ..Default::default() }));
        assert_eq!(st[0].max_scale_count, 1);
        // a fixed-scale column counts every finite input
        let c = one_col(K::Numeric { scale: 2 }, vec![Value::numeric_from_text("1.50", Some(2)).unwrap(), Value::Numeric(Decimal::NaN), Value::numeric_from_text("2", Some(2)).unwrap()]);
        assert_eq!(states(&c, &[Agg::Moments(0)])[0].max_scale_count, 2);
    }

    #[test]
    fn fixed_scale_moments_take_wide_values() {
        let big = Value::numeric_from_text(&format!("1{}.00", z(40)), Some(2)).unwrap(); // 1e40 at scale 2
        assert!(matches!(big, Value::WideNumeric(_)));
        let c = one_col(K::Numeric { scale: 2 }, vec![Value::numeric_from_text("1.50", Some(2)).unwrap(), big]);
        let (sx, sxx) = states(&c, &[Agg::Moments(0)])[0].moments.clone().unwrap();
        // Σx = 1e40 + 1.50 at scale 2, Σx² = 1e80 + 2.25 at scale 4: exact
        assert_eq!(sx, Sum::Exact(BigSum { magnitude: magnitude(&format!("1{}150", z(39))), scale: 2, fixed_scale: true, ..Default::default() }));
        assert_eq!(sxx, Sum::Exact(BigSum { magnitude: magnitude(&format!("1{}22500", z(79))), scale: 4, fixed_scale: true, ..Default::default() }));
        // the reference fails on a value its column's scale can't take, as the engine does
        let bad = vec![Row { id: 1, texts: vec![Some(vec!["x".into()])], values: vec![Value::Numeric(Decimal::Finite { digits: 15, scale: 3 })], excluded: false }];
        for a in [Agg::Sum(0), Agg::Moments(0)] {
            assert!(agg_reference_by(&bad, &c.0, &Pred::True, &[a.clone()], &[]).is_err(), "{a:?}");
        }
    }

    /// `percentile_cont`'s cast is `numeric_float8`, through `float8in`: correctly rounded;
    /// infinite, or zero from a nonzero value, is 22003 naming the text.
    #[test]
    fn percentile_cont_casts_as_float8in() {
        for t in [format!("1{}", z(400)), format!("0.{}1", z(399)), format!("-0.{}1{}1", z(399), z(50)), "9".repeat(1000), format!("-1{}", z(309))] {
            let (_, _, search) = any_col(&[&t, "1"]);
            let e = search.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }], &[], usize::MAX, &mut AllVisible).unwrap_err();
            match diagnostic(&e) {
                Some(Diagnostic::Refused { id: "pushed-expression-error", values, .. }) => {
                    assert!(values.contains(&("cause", "float-out-of-range".to_string())), "{values:?}");
                    assert!(values.contains(&("value", t.clone())), "{t}: {values:?}");
                }
                d => panic!("{t}: {d:?}"),
            }
        }
        for t in [format!("1{}.5", z(60)), format!("0.{}5", z(320)), format!("0.{}5{}1", z(320), z(40)), P127.to_string()] {
            let st = states(&any_col(&[&t]), &[Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }]);
            assert_eq!(st[0].percentiles, [Value::Float(t.parse::<f64>().unwrap())], "{t}");
        }
    }

    /// Wide values held by a state (percentile inputs) are charged by their bytes; percentile_cont
    /// holds each input as the double it casts to.
    #[test]
    fn wide_values_are_charged() {
        let (_, _, search) = any_col(&vec![&*"9".repeat(1000); 200]);
        let e = search.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5], cont: false }], &[], 64 << 10, &mut AllVisible).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })), "{e:?}");
        let (_, _, search) = any_col(&vec![&*"9".repeat(200); 2000]);
        let got = search.aggregate_by(&[Agg::Percentile { col: 0, fractions: vec![0.5], cont: true }], &[], 64 << 10, &mut AllVisible).unwrap();
        assert_eq!(got.groups[0].states[0].percentiles, [Value::Float("9".repeat(200).parse().unwrap())]);
    }

    /// Moments at a large running scale cost each value its own digits: 50,000 values of 1.5 after
    /// one at scale 16,383 (Σx at 16,383, Σx² at 32,766), exact.
    #[test]
    fn moments_at_a_large_running_scale() {
        let tiny = format!("0.{}1", z(16382));
        let texts: Vec<&str> = std::iter::once(tiny.as_str()).chain(std::iter::repeat_n("1.5", 50_000)).collect();
        let (_, _, search) = any_col(&texts);
        let t = std::time::Instant::now();
        let got = search.aggregate_by(&[Agg::Sum(0), Agg::Moments(0)], &[], usize::MAX, &mut AllVisible).unwrap();
        let took = t.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        // 75,000 + 10^−16383 and 112,500 + 10^−32766
        let sx = Sum::Exact(BigSum { magnitude: magnitude(&format!("75000{}1", z(16382))), scale: 16383, ..Default::default() });
        let sxx = Sum::Exact(BigSum { magnitude: magnitude(&format!("112500{}1", z(32765))), scale: 32766, ..Default::default() });
        let st = &got.groups[0].states;
        assert!(st[0].sum == Some(sx.clone()), "Σx differs");
        assert!(st[1].moments == Some((sx, sxx)), "Σx² differs");
        assert_eq!((st[1].count, st[1].max_scale_count), (50_001, 1));
    }

    /// A signed decimal integer by the test's own arithmetic (not `Acc`'s, which the reference
    /// shares): sign, then base-10 digits little-endian, no high zeros.
    type Dec = (bool, Vec<u8>);

    fn dec_norm(mut d: Dec) -> Dec {
        while d.1.last() == Some(&0) {
            d.1.pop();
        }
        d.0 &= !d.1.is_empty();
        d
    }

    /// A numeric's text times 10^`s` (`s` at least its display scale).
    fn dec_at(t: &str, s: usize) -> Dec {
        let (neg, t) = t.strip_prefix('-').map_or((false, t), |r| (true, r));
        let (int, frac) = t.split_once('.').unwrap_or((t, ""));
        dec_norm((neg, format!("{int}{frac}{}", z(s - frac.len())).bytes().rev().map(|c| c - b'0').collect()))
    }

    fn dec_add(a: &Dec, b: &Dec) -> Dec {
        let ge = a.1.len().cmp(&b.1.len()).then_with(|| a.1.iter().rev().cmp(b.1.iter().rev())).is_ge();
        let (big, small) = if ge { (a, b) } else { (b, a) };
        let sign = if a.0 == b.0 { 1 } else { -1 };
        let (mut out, mut carry) = (Vec::new(), 0i32);
        for (i, &d) in big.1.iter().enumerate() {
            let x = d as i32 + sign * *small.1.get(i).unwrap_or(&0) as i32 + carry;
            out.push(x.rem_euclid(10) as u8);
            carry = x.div_euclid(10);
        }
        out.push(carry as u8);
        dec_norm((big.0, out))
    }

    fn dec_mul(a: &Dec, b: &Dec) -> Dec {
        let mut out = vec![0u32; a.1.len() + b.1.len() + 1];
        for (i, &x) in a.1.iter().enumerate() {
            for (j, &y) in b.1.iter().enumerate() {
                out[i + j] += x as u32 * y as u32;
            }
        }
        let mut carry = 0;
        for d in &mut out {
            (*d, carry) = ((*d + carry) % 10, (*d + carry) / 10);
        }
        dec_norm((a.0 != b.0, out.into_iter().map(|d| d as u8).collect()))
    }

    fn dec_text(d: &Dec) -> String {
        d.1.iter().rev().map(|&c| (b'0' + c) as char).collect()
    }

    /// Running-scale sums and moments, the engine's and the reference's, against decimal text:
    /// negative totals, rescales by fewer than nine digits (a limb), exactly nine and more, wide
    /// values and i128's edges, NaN; each set in both orders (the largest scale first and last).
    #[test]
    fn running_scale_sums_by_decimal_text() {
        let sets: Vec<Vec<String>> = vec![
            ["-12.5", "3", "-0.125", "0.0000000000001", "-7.0000000000000", "1.5", "-0.000000000000000000000000000001", "-98765432109876543210987654321098765432109876.5", "0.12"].map(String::from).to_vec(),
            vec![format!("0.{}1", z(40)), "-5".into(), "2.5".into(), format!("-1{}.25", z(50))],
            ["1", "-0.000000001", "0.000000000000000001", "-2", "0.5"].map(String::from).to_vec(),
            ["-0.5", "-0.25", "-0.0000000000000000000125", "NaN", "-170141183460469231731687303715884105728", "-170141183460469231731687303715884105729.5", P127].map(String::from).to_vec(),
        ];
        let scale_of = |t: &str| t.split_once('.').map_or(0, |(_, f)| f.len());
        for texts in sets.iter().flat_map(|t| [t.clone(), t.iter().rev().cloned().collect()]) {
            let finite: Vec<&str> = texts.iter().map(String::as_str).filter(|t| *t != "NaN").collect();
            let s = finite.iter().map(|t| scale_of(t)).max().unwrap();
            let xs: Vec<Dec> = finite.iter().map(|t| dec_at(t, s)).collect();
            let sum = xs.iter().fold((false, vec![]), |a, x| dec_add(&a, x));
            let squares = xs.iter().fold((false, vec![]), |a, x| dec_add(&a, &dec_mul(x, x)));
            let nan = (texts.len() - finite.len()) as u64;
            let exact = |d: &Dec, scale: usize| Sum::Exact(BigSum { negative: d.0, magnitude: magnitude(&dec_text(d)), scale: scale as i16, nan, ..Default::default() });
            let c = any_col(&texts.iter().map(String::as_str).collect::<Vec<_>>());
            let aggs = [Agg::Sum(0), Agg::Moments(0)];
            for got in [c.2.aggregate_by(&aggs, &[], usize::MAX, &mut AllVisible).unwrap(), agg_reference_by(&c.1, &c.0, &Pred::True, &aggs, &[]).unwrap()] {
                let st = &got.groups[0].states;
                assert_eq!(st[0].sum, Some(exact(&sum, s)), "{texts:?}");
                assert_eq!(st[1].moments, Some((exact(&sum, s), exact(&squares, 2 * s))), "{texts:?}");
                assert_eq!(st[1].max_scale_count, finite.iter().filter(|t| scale_of(t) == s).count() as u64, "{texts:?}");
            }
        }
    }
}

/// Aggregates past their budget: what comes back from the tapes is what memory without a limit
/// gives.
mod spill {
    use super::groups::{rand, random_pred};
    use super::tapes::{MemTapes, BLOCK};
    use super::*;
    use bitbm25::{agg_fits, agg_reference_by, diagnostic, key_fits, Agg, AggOutput, AggState, Aggregated, AllVisible, CmpOp, Diagnostic, Filter, Group, GroupKey, IntWidth, Query, Spilled, Sum, TruncUnit, Visibility};
    use std::collections::HashMap;
    use std::io;

    /// A third of the ids must be asked about, and with them every block one is in. One in seven of
    /// those isn't visible.
    struct Third;
    impl Third {
        fn sees(id: u64) -> bool {
            id % 21 != 0
        }
    }
    impl Visibility for Third {
        fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
            ids.start().div_ceil(3) * 3 > *ids.end()
        }
        fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
            Ok(ids.iter().filter(|&&id| Third::sees(id)).count() as u64)
        }
    }

    /// What a run of `aggregate_spilling` gave: every group, whether they came whole, and what was
    /// written.
    struct Ran {
        groups: Vec<Group>,
        whole: bool,
        spilled: Option<Spilled>,
        tapes: MemTapes,
    }

    fn spilling(search: &Search, aggs: &[Agg], keys: &[GroupKey], budget: usize, buffer: usize, third: bool) -> io::Result<Ran> {
        let mut tapes = MemTapes::new(buffer);
        let made = match third {
            true => search.aggregate_spilling(aggs, keys, budget, &mut Third, &mut tapes)?,
            false => search.aggregate_spilling(aggs, keys, budget, &mut AllVisible, &mut tapes)?,
        };
        let mut parts = match made {
            Aggregated::Whole(out) => return Ok(Ran { groups: out.groups, whole: true, spilled: None, tapes }),
            Aggregated::Parts(p) => p,
        };
        let mut groups = Vec::new();
        while let Some(g) = parts.next_group(&mut tapes)? {
            groups.push(g);
        }
        assert!(parts.next_group(&mut tapes)?.is_none(), "a group after the last");
        assert_eq!(tapes.left(), 0, "a tape is left open");
        assert_eq!(parts.spilled().map_or(0, |s| s.written), tapes.written, "the bytes written");
        Ok(Ran { groups, whole: false, spilled: parts.spilled(), tapes })
    }

    /// Groups by their key, compared by their Debug form: it tells every float from every other.
    fn by_key(groups: &[Group]) -> HashMap<String, String> {
        let out: HashMap<String, String> = groups.iter().map(|g| (format!("{:?}", g.key), format!("{g:?}"))).collect();
        assert_eq!(out.len(), groups.len(), "a group comes twice");
        out
    }

    fn assert_same(got: &[Group], want: &AggOutput, what: &str) {
        let (got, want) = (by_key(got), by_key(&want.groups));
        for (k, w) in &want {
            match got.get(k) {
                None => panic!("{what}: group {k} is missing"),
                Some(g) => assert!(g == w, "{what}\n got {g:.3000}\nwant {w:.3000}"),
            }
        }
        assert_eq!(got.len(), want.len(), "{what}: groups nobody has");
    }

    fn id_of(e: &io::Error) -> &'static str {
        match diagnostic(e) {
            Some(Diagnostic::Refused { id, .. }) => id,
            d => panic!("{e:?}: {d:?}"),
        }
    }

    fn kinds() -> Schema {
        schema(&[
            (K::Int, false),
            (K::Float, false),
            (K::Numeric { scale: 2 }, false),
            (K::NumericAny, false),
            (K::Bool, false),
            (K::Uuid, false),
            (K::Date, false),
            (K::Timestamp, false),
            (K::Keyword, false),
            (K::Int, true),
            (K::Keyword, true),
            (K::Range(Box::new(K::Int)), false),
            (K::Keyword, false), // few values, a dictionary's
        ])
    }

    /// `oracle::random_rows`, whose values are few and awkward, with half of the values of most kinds
    /// drawn from many.
    fn rows(seed: u64, s: &Schema, n: usize) -> Vec<Row> {
        let mut next = rand(seed + 7);
        let mut rows = oracle::random_rows(seed, s, n);
        for r in &mut rows {
            for (c, v) in r.values.iter_mut().enumerate() {
                if next() % 2 == 0 || *v == Value::Null {
                    continue;
                }
                let x = next() % 5_000;
                let kw = |x: u64| Value::Keyword(Cow::Owned(format!("value {x:06}").into_bytes()));
                match c {
                    0 => *v = Value::Int(x as i64 - 2_000),
                    1 => *v = Value::Float((x as f64 - 2_500.0) * 1.1f64.powi((x % 400) as i32 - 200)),
                    2 => *v = Value::Numeric(Decimal::Finite { digits: x as i128 * 13, scale: 2 }),
                    3 => {
                        // equal values at several scales
                        let up = next() % 4;
                        *v = Value::Numeric(Decimal::Finite { digits: x as i128 * 10i128.pow(up as u32), scale: (x % 3 + up) as i16 });
                    }
                    7 => *v = Value::Time(x as i64 * 3_600_000_000),
                    8 => *v = kw(x),
                    9 => *v = Value::Multi(Cow::Owned((0..next() % 6).map(|_| Value::Int((next() % 3_000) as i64)).collect())),
                    10 => *v = Value::Multi(Cow::Owned((0..next() % 6).map(|_| kw(next() % 3_000)).collect())),
                    12 => *v = kw(x % 12),
                    _ => {}
                }
            }
        }
        rows
    }

    /// Up to six aggregates of every kind over columns they take, some under FILTERs, some ordered by
    /// the score.
    fn random_aggs(next: &mut dyn FnMut() -> u64, s: &Schema) -> Vec<Agg> {
        let n = s.columns.len() as u64;
        let mut aggs = Vec::new();
        let want = 1 + next() % 6;
        while (aggs.len() as u64) < want {
            let c = (next() % n) as u16;
            let fractions = vec![0.0, 0.37, 0.5, 0.99, 1.0][..1 + (next() % 5) as usize].to_vec();
            let order = |next: &mut dyn FnMut() -> u64| -> Vec<SortKey> {
                (0..next() % 3)
                    .map(|_| match next() % 3 {
                        0 => SortKey::Score,
                        _ => SortKey::Column { col: [0, 1, 3, 8, 12][(next() % 5) as usize], desc: next() % 2 == 0, nulls_first: next() % 2 == 0 },
                    })
                    .collect()
            };
            let a = match next() % 15 {
                0 => Agg::Count(None),
                1 => Agg::Count(Some(c)),
                2 => Agg::Sum(c),
                3 => Agg::Min(c),
                4 => Agg::Max(c),
                5 => Agg::Avg(c),
                6 => Agg::CountDistinct(c),
                7 => Agg::SumDistinct(c),
                8 => Agg::AvgDistinct(c),
                9 => Agg::BoolAnd(c),
                10 => Agg::BoolOr(c),
                11 => Agg::Moments(c),
                12 => Agg::Facet(c),
                13 => Agg::Percentile { col: c, fractions, cont: next() % 2 == 0 },
                _ => Agg::Collect { col: c, order: order(next), limit: [None, Some(0), Some(3), Some(700)][(next() % 4) as usize] },
            };
            if !agg_fits(&a, &s.columns[c as usize]) {
                continue;
            }
            aggs.push(match next() % 3 {
                0 => Agg::Filtered(Box::new(a), random_pred(next)),
                _ => a,
            });
        }
        aggs
    }

    fn random_keys(next: &mut dyn FnMut() -> u64, s: &Schema) -> Vec<GroupKey> {
        let n = s.columns.len() as u64;
        (0..next() % 4)
            .map(|_| match next() % 6 {
                0 => GroupKey::DateTrunc { col: 7, unit: TruncUnit::Day },
                1 => GroupKey::IntDiv { col: 0, sub: Some(3), div: 7, width: IntWidth::I8 },
                2 => GroupKey::Coalesce(Box::new(GroupKey::Column(12)), Value::Keyword(Cow::Borrowed(b"none"))),
                _ => GroupKey::Column((next() % n) as u16),
            })
            .inspect(|k| assert!(key_fits(k, &s.columns[match k { GroupKey::Column(c) => *c, GroupKey::DateTrunc { col, .. } | GroupKey::IntDiv { col, .. } => *col, _ => 12 } as usize])))
            .collect()
    }

    /// Any aggregates, keys, FILTERs and predicate, over three segments, a third of the rows asked
    /// about: at any budget the groups are those that memory without a limit makes, or the error is
    /// the same.
    #[test]
    fn spilled_aggregates_equal_whole() {
        let s = kinds();
        let mut levels = [0; 12];
        for seed in 0..150 {
            let rows = rows(seed, &s, 3_000);
            let mut parts: Vec<Part> = rows.chunks(1_100).map(|c| build_rows(&s, c)).collect();
            if seed % 2 == 1 {
                parts.reverse(); // the lowest ids come last
            }
            let mut next = rand(seed * 3 + 1);
            let search = Search::new(parts, random_pred(&mut next)).unwrap();
            let (aggs, keys, third) = (random_aggs(&mut next, &s), random_keys(&mut next, &s), next() % 3 != 0);
            let whole = match third {
                true => search.aggregate_by(&aggs, &keys, usize::MAX, &mut Third),
                false => search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible),
            };
            for (budget, buffer) in [(2 << 20, BLOCK), (256 << 10, BLOCK), (100 << 10, 512), (24 << 10, 512), (16 << 10, 1024)] {
                let what = format!("seed {seed}, {budget} bytes, asked about {third}: {aggs:?} by {keys:?}");
                match (&whole, spilling(&search, &aggs, &keys, budget, buffer, third)) {
                    (Ok(want), Ok(got)) => {
                        assert_same(&got.groups, want, &what);
                        if got.whole {
                            assert_eq!(format!("{:?}", got.groups), format!("{:?}", want.groups), "{what}: another order");
                        }
                        levels[got.spilled.map_or(0, |s| s.levels as usize).min(11)] += 1;
                    }
                    (Err(want), Err(got)) => assert_eq!(id_of(&got), id_of(want), "{what}"),
                    (Ok(_), Err(e)) => panic!("{what}: {e:?}"),
                    (Err(e), Ok(_)) => panic!("{what}: no error, where memory without a limit gives {e:?}"),
                }
            }
        }
        eprintln!("runs by the levels they split: {levels:?}");
        assert!([0, 1, 2, 4].iter().all(|&l| levels[l] > 0), "not every depth was reached: {levels:?}");
    }

    /// Nothing is written at the budget that an aggregate takes. A byte less, and it is.
    #[test]
    fn spill_starts_at_need() {
        let s = kinds();
        let rows = rows(5, &s, 3_000);
        let search = Search::new(rows.chunks(1_600).map(|c| build_rows(&s, c)).collect(), Pred::True).unwrap();
        let few = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(100) });
        let cases = [
            (vec![Agg::Count(None), Agg::Sum(3)], vec![GroupKey::Column(8)]),
            (vec![Agg::CountDistinct(0)], vec![]),
            (vec![Agg::CountDistinct(12), Agg::Facet(12)], vec![GroupKey::Column(0)]),
            (vec![Agg::Percentile { col: 1, fractions: vec![0.5], cont: true }, Agg::Filtered(Box::new(Agg::Count(None)), few)], vec![GroupKey::Column(12)]),
        ];
        for (aggs, keys) in cases {
            for third in [false, true] {
                let run = |budget| spilling(&search, &aggs, &keys, budget, 512, third).unwrap();
                let (mut no, mut yes) = (0, 64 << 20);
                while yes - no > 1 {
                    let mid = (no + yes) / 2;
                    if run(mid).tapes.made() == 0 { yes = mid } else { no = mid }
                }
                let refused = match third {
                    true => search.aggregate_by(&aggs, &keys, no, &mut Third),
                    false => search.aggregate_by(&aggs, &keys, no, &mut AllVisible),
                };
                let e = refused.unwrap_err();
                let Some(Diagnostic::Refused { id: "agg-memory-exceeded", values, .. }) = diagnostic(&e) else { panic!("{e:?}") };
                assert_eq!(values[0], ("used", yes.to_string()), "what it takes at its peak");
                let (fits, spills) = (run(yes), run(no));
                assert!(spills.tapes.made() > 0 && spills.spilled.is_some());
                assert!(fits.tapes.made() == 0 && fits.spilled.is_none());
                assert_eq!(by_key(&fits.groups), by_key(&spills.groups), "{aggs:?} by {keys:?}");
            }
        }
    }

    /// Groups held in words, with keys that are numbers or keywords and any counts, sums and extremes, some
    /// under FILTERs, over several segments whose dictionaries differ, deleted rows and rows that must be
    /// asked about, NULLs, the kinds' least and greatest values, and empty, long and nearly equal keywords:
    /// the reference's groups in memory and from the tapes, and in memory the other layout's to the last bit,
    /// in its order.
    #[test]
    fn groups_in_words_equal_the_reference() {
        let s = kinds();
        let keyed = [0u16, 4, 6, 7, 8, 12, 8, 12]; // int, bool, date, timestamp, two keywords
        let kw = |b: Vec<u8>| Value::Keyword(Cow::Owned(b));
        let long = |last: u8| kw([&[b'l'; 1_500][..], &[last]].concat());
        let awkward = [kw(vec![]), kw(b"v".into()), kw(b"value".into()), kw(b"value 00".into()), long(b'a'), long(b'b'), kw(vec![0xff; 8]), kw(vec![0xff; 9]), kw(vec![0; 3]), kw(vec![0; 4]), Value::Null];
        let (mut spilled, mut levels) = (0, 0);
        for seed in 0..152 {
            let mut next = rand(seed * 5 + 2);
            let mut all = rows(seed + 500, &s, 3_000);
            for (i, r) in all.iter_mut().enumerate() {
                // (the second segment's dictionaries begin with words the others lack: one code, other words)
                if i / 1_100 == 1 && next() % 2 == 0 {
                    r.values[8] = Value::Keyword(Cow::Owned(format!("early {}", next() % 60).into_bytes()));
                    r.values[12] = Value::Keyword(Cow::Owned(format!("early {}", next() % 6).into_bytes()));
                }
                if next() % 8 == 0 {
                    r.values[8] = awkward[(next() % awkward.len() as u64) as usize].clone();
                }
                if next() % 40 == 0 {
                    r.values[0] = [Value::Int(i64::MIN), Value::Int(i64::MAX), Value::Int(-1), Value::Null][(next() % 4) as usize].clone();
                    r.values[6] = [Value::Date(i32::MIN), Value::Date(i32::MAX), Value::Null][(next() % 3) as usize].clone();
                    r.values[7] = [Value::Time(i64::MIN), Value::Time(i64::MAX), Value::Null][(next() % 3) as usize].clone();
                }
            }
            // the last seeds: 7 to 9 keys (words hold 8), of which only the last tells its NULLs from its zeros
            let keys: Vec<u16> = match seed {
                0..140 => (0..1 + next() % 3).map(|_| keyed[(next() % keyed.len() as u64) as usize]).collect(),
                _ => {
                    let (n, last) = (6 + seed as usize % 3, keyed[seed as usize / 3 % keyed.len()]);
                    keyed.iter().cycle().filter(|&&c| c != last).take(n).chain([&last]).copied().collect()
                }
            };
            let keys: Vec<GroupKey> = keys.into_iter().map(GroupKey::Column).collect();
            let aggs: Vec<Agg> = (0..1 + next() % 5)
                .map(|_| {
                    let (any, sums, scalar) = ((next() % 13) as u16, (next() % 4) as u16, [0u16, 1, 2, 3, 4, 5, 6, 7, 8, 12][(next() % 10) as usize]);
                    let a = match next() % 6 {
                        0 => Agg::Count(None),
                        1 => Agg::Count(Some(any)),
                        2 => Agg::Sum(sums),
                        3 => Agg::Avg(sums),
                        4 => Agg::Min(scalar),
                        _ => Agg::Max(scalar),
                    };
                    if next() % 3 == 0 { Agg::Filtered(Box::new(a), random_pred(&mut next)) } else { a }
                })
                .collect();
            let pred = random_pred(&mut next);
            let what = format!("seed {seed}: {aggs:?} by {keys:?}");
            let want = agg_reference_by(&all, &s, &pred, &aggs, &keys).unwrap();
            bitbm25::force_plain_columns(seed % 5 == 4); // (keywords without a dictionary, as they are where most differ)
            let mut parts: Vec<Part> = all.chunks(1_100).map(|c| build_rows(&s, c)).collect();
            bitbm25::force_plain_columns(false);
            if seed % 4 > 1 {
                parts.reverse(); // the lowest ids come last
            }
            let (search, third) = (Search::new(parts, pred).unwrap(), seed % 2 == 0);
            let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            assert_same(&got.groups, &want, &what);
            let seen = if third { search.aggregate_by(&aggs, &keys, usize::MAX, &mut Third).unwrap() } else { got };
            assert_eq!(format!("{:?}", seen.groups), format!("{:?}", in_entries(&search, &aggs, &keys, third).groups), "{what}: the other layout");
            for budget in [100 << 10, 24 << 10, 16 << 10] {
                let ran = spilling(&search, &aggs, &keys, budget, 512, third).unwrap();
                assert_same(&ran.groups, &seen, &format!("{what}, {budget} bytes"));
                spilled += ran.spilled.is_some() as usize;
                levels = levels.max(ran.spilled.map_or(0, |s| s.levels));
            }
        }
        assert!(spilled > 100 && levels > 1, "{spilled} runs wrote, in {levels} levels at most");
    }

    /// A group whose DISTINCTs and facets are of numbers reads its rows once, and each value once more
    /// after it was written: at most 8 bytes a row for a DISTINCT, 16 for a facet, which are written once
    /// too. Few values with many rows aren't written at all.
    #[test]
    fn a_distinct_reads_its_rows_once() {
        const ROWS: u64 = 60_000;
        let s = schema(&[(K::Int, false), (K::Timestamp, false), (K::Int, false), (K::Float, false)]);
        let row = |id: u64| Row {
            id,
            texts: vec![None],
            values: vec![Value::Int((id * 7919 % 50_021) as i64), Value::Time((id * 31 % 40_009) as i64), Value::Int(id as i64 % 9), Value::Float(if id % 3 == 0 { -0.0 } else { (id % 30_011) as f64 })],
            excluded: false,
        };
        let rows: Vec<Row> = (0..ROWS).map(row).collect();
        let search = Search::new(rows.chunks(25_000).map(|c| build_rows(&s, c)).collect(), Pred::True).unwrap();
        for (aggs, values) in [
            (vec![Agg::CountDistinct(0)], 8),
            (vec![Agg::Count(None), Agg::Max(0), Agg::SumDistinct(0), Agg::CountDistinct(2), Agg::Facet(2)], 8),
            (vec![Agg::CountDistinct(3), Agg::Facet(1), Agg::AvgDistinct(0)], 8 + 16 + 8),
        ] {
            for third in [false, true] {
                let whole = match third {
                    true => search.aggregate_by(&aggs, &[], usize::MAX, &mut Third).unwrap(),
                    false => search.aggregate_by(&aggs, &[], usize::MAX, &mut AllVisible).unwrap(),
                };
                let ran = spilling(&search, &aggs, &[], 512 << 10, 512, third).unwrap();
                assert_same(&ran.groups, &whole, &format!("{aggs:?}"));
                let spilled = ran.spilled.expect("it wrote");
                assert!(spilled.levels > 1, "{spilled:?}");
                let most = ROWS * (8 + values);
                assert!(ran.tapes.read <= most && ran.tapes.written <= most, "{aggs:?}: read {}, wrote {}, of at most {most}", ran.tapes.read, ran.tapes.written);
            }
        }
    }

    /// The distinct values of one group past the budget are what memory without a limit gives, whatever
    /// their kind and however their column is stored: every kind that is gathered by its 8 bytes (int, date,
    /// timestamps, bool, and float for a count), and those that aren't. A segment keeps a column as it is
    /// where some value has no code, or where that is faster.
    #[test]
    fn distinct_values_of_one_group_equal_whole() {
        let kinds = [K::Int, K::Float, K::Date, K::Timestamp, K::TimestampTz, K::Bool, K::Numeric { scale: 2 }, K::NumericAny, K::Uuid, K::Keyword];
        let s = schema(&kinds.iter().map(|k| (k.clone(), false)).collect::<Vec<_>>());
        let mut next = rand(77);
        let mut rows = oracle::random_rows(3, &s, 12_000);
        for r in &mut rows {
            if next() % 50 == 0 {
                r.values = vec![Value::Null; kinds.len()];
                continue;
            }
            let x = next() % 6_000;
            let floats = [f64::NAN, -0.0, 0.0, f64::INFINITY, f64::NEG_INFINITY, 5e-324, -1.5];
            r.values = vec![
                Value::Int(if x < 3 { [i64::MIN, i64::MAX, -1][x as usize] } else { x as i64 }),
                Value::Float(if x < 700 { floats[(x % 7) as usize] } else { x as f64 * 1.1f64.powi((x % 300) as i32 - 150) }),
                Value::Date(if x < 3 { [i32::MIN, i32::MAX, -1][x as usize] } else { x as i32 }),
                Value::Time(if x < 3 { [i64::MIN, i64::MAX, -1][x as usize] } else { x as i64 }),
                Value::Time(-(x as i64)),
                Value::Bool(x % 3 == 0),
                Value::Numeric(if x < 9 { [Decimal::NaN, Decimal::PosInf, Decimal::NegInf][(x % 3) as usize] } else { Decimal::Finite { digits: x as i128, scale: 2 } }),
                Value::Numeric(Decimal::Finite { digits: (x / 10) as i128 * 10, scale: (next() % 2) as i16 }),
                Value::Uuid((x as u128).to_be_bytes()),
                Value::Keyword(Cow::Owned(format!("value {x}").into_bytes())),
            ];
        }
        for plain in [true, false] {
            bitbm25::force_plain_columns(plain);
            let parts = rows.chunks(5_000).map(|c| build_rows(&s, c)).collect();
            bitbm25::force_plain_columns(false);
            let search = Search::new(parts, Pred::True).unwrap();
            for (c, spec) in (0..).zip(&s.columns) {
                for agg in [Agg::CountDistinct(c), Agg::SumDistinct(c), Agg::AvgDistinct(c), Agg::Facet(c)].into_iter().filter(|a| agg_fits(a, spec)) {
                    let what = format!("{agg:?} of {:?}, plain {plain}", spec.kind);
                    let want = search.aggregate_by(std::slice::from_ref(&agg), &[], usize::MAX, &mut AllVisible).unwrap();
                    assert!(want.groups[0].states[0].count > 0, "{what}");
                    let ran = spilling(&search, &[agg], &[], 32 << 10, 512, false).unwrap();
                    assert!(ran.spilled.is_some() || spec.kind == K::Bool, "{what}: it fitted");
                    assert_same(&ran.groups, &want, &what);
                }
            }
        }
    }


    /// `aggs` by `keys` in the layout that fits every aggregate: asked with one that no words hold,
    /// whose state is left out.
    fn in_entries(search: &Search, aggs: &[Agg], keys: &[GroupKey], third: bool) -> AggOutput {
        let aggs: Vec<Agg> = aggs.iter().cloned().chain([Agg::CountDistinct(0)]).collect();
        let mut out = match third {
            true => search.aggregate_by(&aggs, keys, usize::MAX, &mut Third).unwrap(),
            false => search.aggregate_by(&aggs, keys, usize::MAX, &mut AllVisible).unwrap(),
        };
        out.groups.iter_mut().for_each(|g| drop(g.states.pop()));
        out
    }

    /// Sums and averages of numerics and floats held in words are exact whatever comes: values that pass
    /// an i128 or its scale, wide digits, NaN, infinities, floats far apart, of the least or the largest
    /// magnitude, or that cancel. Each is the reference's, and the other layout's to the last bit.
    #[test]
    fn sums_in_words_stay_exact() {
        const GROUPS: u64 = 400;
        let s = schema(&[(K::Int, false), (K::Numeric { scale: 2 }, false), (K::NumericAny, false), (K::Float, false)]);
        let dec = |digits: i128, scale: i16| Value::Numeric(Decimal::Finite { digits, scale });
        let wide = |t: &str, scale| Value::numeric_from_text(t, scale).unwrap();
        let sixty = "7".repeat(60);
        let specials = [Value::Numeric(Decimal::NaN), Value::Numeric(Decimal::PosInf), Value::Numeric(Decimal::NegInf)];
        let mut money: Vec<Value> = [i128::MAX, i128::MIN, i128::MAX - 1, i128::MAX / 2, i128::MIN / 2, 1, -1, 0].map(|d| dec(d, 2)).into();
        money.extend([wide(&format!("{sixty}.25"), Some(2)), wide(&format!("-{sixty}.25"), Some(2))]);
        let mut any: Vec<Value> = [(i128::MAX, 0), (i128::MIN, 0), (1, 38), (-1, 39), (7, 60), (0, 45), (0, 0), (1, 16_383), (i128::MAX / 9, 1), (i128::MIN, 20)].map(|(d, scale)| dec(d, scale)).into();
        any.extend([wide(&format!("{sixty}.5"), None), wide(&format!("-0.{sixty}"), None)]);
        for v in [&mut money, &mut any] {
            v.extend(specials.clone());
        }
        let floats = [f64::MAX, -f64::MAX, f64::MIN_POSITIVE, -5e-324, 5e-324, 2.2250738585072011e-308, 1e300, -1e300, 1e-300, 9007199254740993.0, 9007199254740992.0, 1.0, 0.5, 0.0, -0.0, 1e23, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::EPSILON];
        let few = Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Lt, value: dec(0, 2) });
        for seed in 0..12u64 {
            let mut next = rand(seed + 900);
            let mut rows = oracle::random_rows(seed, &s, 6_000);
            for r in &mut rows {
                let group = next() % GROUPS;
                // (a third of the groups has ordinary values alone, a third one awkward among a dozen)
                let awkward = match group % 3 { 0 => false, 1 => next() % 12 == 0, _ => next() % 2 == 0 };
                let x = (next() % 2_000_000) as i128 - 1_000_000;
                r.values[0] = Value::Int(group as i64);
                r.values[1] = if awkward { money[(next() % money.len() as u64) as usize].clone() } else { dec(x, 2) };
                r.values[2] = if awkward { any[(next() % any.len() as u64) as usize].clone() } else { dec(x, (next() % 5) as i16) };
                r.values[3] = Value::Float(if awkward { floats[(next() % 20) as usize] } else { x as f64 / 100.0 * 2f64.powi((next() % 9) as i32) });
                for v in &mut r.values[1..4] {
                    if next() % 20 == 0 {
                        *v = Value::Null;
                    }
                }
            }
            let aggs = [Agg::Sum(1), Agg::Avg(2), Agg::Sum(3), Agg::Filtered(Box::new(Agg::Sum(2)), few.clone()), Agg::Avg(1), Agg::Count(None)];
            let keys = [GroupKey::Column(0)];
            let search = Search::new(rows.chunks(2_100).map(|c| build_rows(&s, c)).collect(), Pred::True).unwrap();
            let want = agg_reference_by(&rows, &s, &Pred::True, &aggs, &keys).unwrap();
            let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            assert_same(&got.groups, &want, &format!("seed {seed}"));
            assert_eq!(format!("{:?}", got.groups), format!("{:?}", in_entries(&search, &aggs, &keys, false).groups), "seed {seed}: the other layout");
            for budget in [100 << 10, 24 << 10] {
                let ran = spilling(&search, &aggs, &keys, budget, 512, false).unwrap();
                assert_same(&ran.groups, &want, &format!("seed {seed}, {budget} bytes"));
            }
        }
    }

    /// A segment has the columns of the schema it was built under, and a schema grows (a jsonb path that a
    /// later row brings): a column that a part lacks is NULL in all its rows. As a key and under every
    /// aggregate, with that part first and last, in memory and from the tapes: the reference's groups, and
    /// the other layout's.
    #[test]
    fn columns_that_a_part_lacks_are_null() {
        let kinds = [(K::Int, false), (K::Int, false), (K::Keyword, false), (K::Numeric { scale: 2 }, false), (K::Float, false), (K::Int, false), (K::NumericAny, false), (K::Keyword, false)];
        // the parts' schemas: without any keyword, without the numbers after the first, and whole
        let schemas = [(2, 0), (3, 1), (8, 2)].map(|(n, paths)| {
            let mut s = schema(&kinds[..n]);
            s.id = SchemaId { base: 7, paths };
            s
        });
        let whole = Arc::new(schemas[2].clone());
        let few = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(4) });
        let mut levels = [0; 3];
        // (`skew`: most rows that have a keyword have one keyword, else NULL has the most rows)
        for (last, skew) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut next = rand(31 + last as u64 + 2 * skew as u64);
            let mut all = Vec::new();
            for (i, s) in schemas.iter().enumerate() {
                for _ in 0..[300, 900, 2_400][i] {
                    let x = next() % 1_500;
                    let kw = |x: u64| Value::Keyword(Cow::Owned(format!("value {x:05}").into_bytes()));
                    let word = if skew && next() % 5 > 0 { 7 } else { x };
                    let dec = |scale| Value::Numeric(Decimal::Finite { digits: x as i128 * 7 - 900, scale });
                    let mut values = vec![Value::Int((x % 9) as i64), Value::Int(x as i64 * 3), kw(word), dec(2), Value::Float(x as f64 / 4.0), Value::Int(-(x as i64)), dec((x % 4) as i16), kw(x % 40)];
                    let had = s.columns.len();
                    values[had..].fill(Value::Null);
                    all.push((i, Row { id: all.len() as u64, texts: vec![None], values, excluded: x % 17 == 0 }));
                }
            }
            let mut parts: Vec<Part> = (0..3).map(|i| build_rows(&schemas[i], &all.iter().filter(|r| r.0 == i).map(|r| r.1.clone()).collect::<Vec<_>>())).collect();
            if last {
                parts.reverse();
            }
            let rows: Vec<Row> = all.into_iter().map(|r| r.1).collect();
            let search = Search::in_schema(whole.clone(), parts, Pred::True).unwrap();
            let of = |c: u16| [vec![Agg::Count(Some(c)), Agg::Min(c), Agg::Max(c)], if matches!(kinds[c as usize].0, K::Keyword) { vec![] } else { vec![Agg::Sum(c), Agg::Avg(c)] }].concat();
            let every: Vec<Agg> = (2..8).flat_map(of).chain([Agg::Filtered(Box::new(Agg::Max(2)), few.clone())]).collect();
            for keys in [&[2u16][..], &[2, 0], &[0, 2], &[5], &[0, 5], &[7], &[7, 2, 5], &[0]] {
                let keys: Vec<GroupKey> = keys.iter().map(|&c| GroupKey::Column(c)).collect();
                for aggs in [vec![Agg::Count(None)], every.clone()] {
                    let what = format!("last {last}, skew {skew}, {} aggregates by {keys:?}", aggs.len());
                    let want = agg_reference_by(&rows, &whole, &Pred::True, &aggs, &keys).unwrap();
                    let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
                    assert_same(&got.groups, &want, &what);
                    for third in [false, true] {
                        let seen = in_entries(&search, &aggs, &keys, third);
                        for budget in [100 << 10, 24 << 10, 3 << 10] {
                            let ran = spilling(&search, &aggs, &keys, budget, 256, third).unwrap();
                            assert_same(&ran.groups, &seen, &format!("{what}, {budget} bytes, asked about {third}"));
                            levels[ran.spilled.map_or(0, |s| s.levels as usize).min(2)] += 1;
                        }
                    }
                }
            }
        }
        assert!(levels.iter().all(|&n| n > 0), "runs in memory, split once, and more often: {levels:?}");
    }

    /// More keywords than a cache holds, which are looked up a block at a time: new ones in every block, many
    /// times over in later segments, and the first NULL among new ones, after all of that. As one key and
    /// beside another the groups are the other layout's, in its order; so too where the last rows must be
    /// asked about, which come one by one after the blocks.
    #[test]
    fn many_keywords_are_looked_up_by_blocks() {
        struct Late;
        impl Visibility for Late {
            fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
                *ids.end() < 45_000
            }
            fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
                Ok(ids.len() as u64)
            }
        }
        let s = schema(&[(K::Int, false), (K::Keyword, false), (K::Keyword, false)]);
        let mut next = rand(5);
        let kw = |x: u64| Value::Keyword(Cow::Owned(format!("value {x:07}").into_bytes()));
        // (the first NULL from 25,100 on is in the middle of its block)
        for null_from in [0, 25_100, 60_000] {
            let rows: Vec<Row> = (0..60_000u64)
                .map(|id| {
                    let new = if id < 40_000 { id * 7_919 % 40_000 } else { next() % 50_000 };
                    let word = |salt: u64| if id >= null_from && next_null(id, salt) { Value::Null } else { kw(new + salt) };
                    Row { id, texts: vec![None], values: vec![Value::Int((id % 3) as i64), word(0), word(1)], excluded: false }
                })
                .collect();
            fn next_null(id: u64, salt: u64) -> bool {
                (id + salt) % 97 == 5
            }
            for plain in [false, true] {
                bitbm25::force_plain_columns(plain);
                let parts = rows.chunks(13_000).map(|c| build_rows(&s, c)).collect();
                bitbm25::force_plain_columns(false);
                let search = Search::new(parts, Pred::True).unwrap();
                let aggs = [Agg::Count(None), Agg::Sum(0), Agg::Min(2)];
                for keys in [&[1u16][..], &[1, 0], &[0, 2, 1]] {
                    let keys: Vec<GroupKey> = keys.iter().map(|&c| GroupKey::Column(c)).collect();
                    let what = format!("NULLs from {null_from}, plain {plain}, by {keys:?}");
                    let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
                    assert!(format!("{:?}", got.groups) == format!("{:?}", in_entries(&search, &aggs, &keys, false).groups), "{what}");
                    let late = search.aggregate_by(&aggs, &keys, usize::MAX, &mut Late).unwrap();
                    assert!(format!("{:?}", late.groups) == format!("{:?}", got.groups), "{what}, the last rows asked about");
                    let ran = spilling(&search, &aggs, &keys, 1 << 20, 512, false).unwrap();
                    assert!(ran.spilled.is_some(), "{what}");
                    assert_same(&ran.groups, &got, &what);
                }
            }
        }
    }

    /// Two values apart by any power, and the first taken away again: what is left is the second, to its
    /// last bit, wherever an i128 ends to hold both. And the two of them.
    #[test]
    fn sums_in_words_end_where_an_i128_does() {
        let s = schema(&[(K::Int, false), (K::NumericAny, false), (K::Float, false)]);
        let dec = |digits: i128, scale: i16| Value::Numeric(Decimal::Finite { digits, scale });
        let mut rows = Vec::new();
        let mut both = Vec::new();
        for by in 0..160i64 {
            let low = 1.7 * 2f64.powi(-by as i32);
            for x in [1.3, low] {
                both.push(Row { id: both.len() as u64, texts: vec![None], values: vec![Value::Int(by), Value::Null, Value::Float(x)], excluded: false });
            }
            let (a, b) = ((dec(17, 0), 1.3), (dec(23, by as i16), low));
            for (of, order) in [[a.clone(), b.clone(), (dec(-17, 0), -1.3)], [b, a, (dec(-17, 0), -1.3)]].into_iter().enumerate() {
                for (v, x) in order {
                    rows.push(Row { id: rows.len() as u64, texts: vec![None], values: vec![Value::Int(2 * by + of as i64), v, Value::Float(x)], excluded: false });
                }
            }
        }
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::True).unwrap();
        let out = search.aggregate(&[Agg::Sum(1), Agg::Sum(2)], &[0], &mut AllVisible).unwrap();
        assert_eq!(out.groups.len(), 320);
        for (g, i) in out.groups.iter().zip(0..) {
            let (by, n, x) = (i / 2, &g.states[0], &g.states[1]);
            let Some(Sum::Exact(n)) = &n.sum else { panic!("{n:?}") };
            assert_eq!((n.negative, &n.magnitude[..], n.scale), (false, &[23u8][..], by), "10^-{by}");
            assert_eq!(x.sum, Some(Sum::Float(1.7 * 2f64.powi(-by as i32))), "2^-{by}");
        }
        let search = Search::new(vec![build_rows(&s, &both)], Pred::True).unwrap();
        for (g, by) in search.aggregate(&[Agg::Sum(2)], &[0], &mut AllVisible).unwrap().groups.iter().zip(0..) {
            assert_eq!(g.states[0].sum, Some(Sum::Float(1.3 + 1.7 * 2f64.powi(-by))), "1.3 + 1.7 x 2^-{by}"); // (one sum of two doubles is rounded once)
        }
    }

    /// A float sum is rounded once, to the nearest double and of two to the even one, at every exponent: a
    /// value alone, and a value with half its last bit, with a hair more and with a hair less than that;
    /// either sign, half of them after a sum far above has come and gone. What each must give is the value's
    /// bits, or the next ones.
    #[test]
    fn float_sums_round_at_every_exponent() {
        let s = schema(&[(K::Int, false), (K::Float, false)]);
        let mut next = rand(17);
        let least = 5e-324;
        let mut groups: Vec<(Vec<f64>, f64)> = Vec::new();
        for exp in 0..2047u64 {
            let top = f64::from_bits(exp << 52 | ((1 << 52) - 1));
            let half = (top - f64::from_bits(top.to_bits() - 1)) / 2.0; // (0 where the last bit is the least double)
            for frac in [0, 1, (1 << 52) - 1, next() >> 12] {
                let bits = exp << 52 | frac;
                let x = f64::from_bits(bits);
                let mut sums = vec![(vec![x], bits)];
                if half > 0.0 {
                    sums.extend([(vec![x, half], bits + (bits & 1)), (vec![x, half, least], bits + 1), (vec![x, half, -least], bits)]);
                }
                for (values, want) in sums {
                    for sign in [1.0, -1.0] {
                        let mut values: Vec<f64> = values.iter().map(|v| v * sign).collect();
                        if next() % 2 == 0 {
                            values.splice(0..0, [f64::MAX, -f64::MAX]);
                        }
                        groups.push((values, f64::from_bits(want) * sign));
                    }
                }
            }
        }
        let rows = groups.iter().zip(0..).flat_map(|((values, _), g)| values.iter().map(move |&x| vec![Value::Int(g), Value::Float(x)]));
        let rows: Vec<Row> = rows.zip(0..).map(|(values, id)| Row { id, texts: vec![None], values, excluded: false }).collect();
        let parts: Vec<Part> = rows.chunks(70_001).map(|c| build_rows(&s, c)).collect();
        let aggs = [Agg::Sum(1), Agg::Avg(1)];
        let check = |found: &[AggState], g: usize, how: &str| {
            for st in found {
                let Some(Sum::Float(x)) = st.sum else { panic!("{how}: {st:?}") };
                assert!(x == groups[g].1, "{how}: {:?} gave {x:e}, not {:e}", groups[g].0, groups[g].1); // (a sum of 0 has no sign)
            }
        };
        for g in (0..groups.len()).step_by(13) {
            let one = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(g as i64) });
            let out = Search::new(parts.clone(), one).unwrap().aggregate(&aggs, &[], &mut AllVisible).unwrap();
            check(&out.groups[0].states, g, "without a key");
        }
        let search = Search::new(parts, Pred::True).unwrap();
        let keys = [GroupKey::Column(0)];
        let whole = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap().groups;
        let entries = in_entries(&search, &aggs, &keys, false).groups;
        let ran = spilling(&search, &aggs, &keys, 1 << 20, 512, false).unwrap();
        assert!(ran.spilled.is_some());
        for (found, how) in [(whole, "by a key"), (entries, "in the other layout"), (ran.groups, "from the tapes")] {
            assert_eq!(found.len(), groups.len());
            for group in &found {
                let Value::Int(g) = group.key[0] else { panic!("{:?}", group.key) };
                check(&group.states, g as usize, how);
            }
        }
    }

    /// What a host is told that groups in words take (`bytes_in_words`) is enough to make them, beside what
    /// the rows read take, and half of it isn't: around the counts where what holds them doubles.
    #[test]
    fn groups_in_words_take_what_a_host_is_told() {
        let s = schema(&[(K::Int, false), (K::Int, false), (K::Keyword, false), (K::Numeric { scale: 2 }, false), (K::Float, false)]);
        for n in [1_000, 4_096, 4_097, 10_000, 24_000, 25_000] {
            let row = |id: u64| {
                let k = id * 7_919 % n;
                let name = Value::Keyword(Cow::Owned(format!("order {k:09}").into_bytes()));
                Row { id, texts: vec![None], values: vec![Value::Int(k as i64), Value::Int(id as i64), name, Value::Numeric(Decimal::Finite { digits: id as i128, scale: 2 }), Value::Float(id as f64)], excluded: false }
            };
            let search = Search::new(vec![build_rows(&s, &(0..2 * n).map(row).collect::<Vec<_>>())], Pred::True).unwrap();
            for keys in [&[0u16][..], &[2], &[2, 0], &[0, 1, 2]] {
                let groups = if keys.contains(&1) { 2 * n } else { n };
                let keys: Vec<GroupKey> = keys.iter().map(|&c| GroupKey::Column(c)).collect();
                for aggs in [vec![], vec![Agg::Count(None)], vec![Agg::Count(None), Agg::Sum(1)], vec![Agg::Sum(3)], vec![Agg::Avg(4), Agg::Max(2)]] {
                    let told = bitbm25::bytes_in_words(&aggs, &keys, &s.columns, groups as usize).unwrap();
                    let ran = |budget: usize| spilling(&search, &aggs, &keys, budget, 512, false).unwrap().spilled;
                    let what = format!("{groups} groups of {aggs:?} by {keys:?}, {told} bytes");
                    assert!(ran(told + (16 << 10) + n as usize).is_none(), "{what}: not enough");
                    assert!(ran(told / 2).is_some(), "{what}: half is enough");
                }
            }
        }
        let count = [Agg::Count(None)];
        assert_eq!(bitbm25::bytes_in_words(&count, &[], &s.columns, 1), None);
        assert_eq!(bitbm25::bytes_in_words(&count, &[GroupKey::Column(4)], &s.columns, 1), None);
        assert_eq!(bitbm25::bytes_in_words(&[Agg::CountDistinct(0)], &[GroupKey::Column(0)], &s.columns, 1), None);
    }

    /// Splitting ends where every value, or every group, is the same: neither a hash nor a range tells
    /// such rows apart.
    #[test]
    fn equal_values_end_the_recursion() {
        const ROWS: u64 = 1_000_000;
        let s = schema(&[(K::Int, false), (K::Keyword, false)]);
        let mut b = builder_of(&s, &[]);
        for id in 0..ROWS {
            b.add_row(id, &[None], &[Value::Int(42), Value::Keyword(Cow::Borrowed(b"the same in every row"))]).unwrap();
        }
        let search = Search::new(vec![Part::new(b.finish().unwrap(), None)], Pred::True).unwrap();
        let percentile = |col, cont| Agg::Percentile { col, fractions: vec![0.0, 0.5, 1.0], cont };
        let kw = Value::Keyword(Cow::Borrowed(b"the same in every row"));
        for keys in [vec![], vec![GroupKey::Column(0)]] {
            let aggs = [percentile(0, true), percentile(1, false), Agg::CountDistinct(0), Agg::SumDistinct(0), Agg::Facet(1), Agg::Collect { col: 0, order: vec![SortKey::Column { col: 1, desc: false, nulls_first: false }], limit: Some(400_000) }];
            let ran = spilling(&search, &aggs, &keys, 256 << 10, BLOCK, false).unwrap();
            let [g] = &ran.groups[..] else { panic!("{} groups", ran.groups.len()) };
            assert_eq!(g.rows, ROWS);
            assert_eq!(g.states[0].percentiles, vec![Value::Float(42.0); 3]);
            assert_eq!(g.states[1].percentiles, vec![kw.clone(); 3]);
            assert_eq!((g.states[2].distinct, g.states[3].distinct), (Some(1), Some(1)));
            assert_eq!(g.states[4].buckets, [(kw.clone(), ROWS)]);
            assert_eq!((g.states[5].count, g.states[5].values.len()), (ROWS, 400_000));
            let spilled = ran.spilled.expect("it wrote");
            assert!(spilled.levels > 1 && spilled.levels < 8, "{spilled:?}");
        }
    }

    /// A group that passes the budget by itself shows equal values as its lowest id has them, its key
    /// too, wherever that row stands: here in the last part, after ten others.
    #[test]
    fn one_group_shows_its_lowest_ids_values() {
        let s = schema(&[(K::NumericAny, false), (K::Float, false), (K::Int, false)]);
        let row = |id: u64| {
            let first = id == 0;
            let one = Value::Numeric(Decimal::Finite { digits: if first { 1 } else { 100 }, scale: if first { 0 } else { 2 } });
            Row { id, texts: vec![None], values: vec![one, Value::Float(if first { -0.0 } else { 0.0 }), Value::Int(id as i64)], excluded: false }
        };
        let parts = (0..=10u64).rev().map(|p| build_rows(&s, &(p * 1_000..(p + 1) * 1_000).map(row).collect::<Vec<_>>()));
        let search = Search::new(parts.collect(), Pred::True).unwrap();
        let aggs = [Agg::CountDistinct(2), Agg::Min(0), Agg::Max(1), Agg::Facet(2), Agg::SumDistinct(0)];
        let keys = [GroupKey::Column(0), GroupKey::Column(1)];
        let ran = spilling(&search, &aggs, &keys, 16 << 10, 512, true).unwrap();
        assert!(ran.spilled.expect("it wrote").levels > 1);
        let [g] = &ran.groups[..] else { panic!("{} groups", ran.groups.len()) };
        let one = |digits, scale| Value::Numeric(Decimal::Finite { digits, scale });
        // (id 0 isn't visible to `Third`, so it is the second row that shows)
        assert_eq!(format!("{:?}", g.key), format!("{:?}", [one(100, 2), Value::Float(0.0)]));
        let ran = spilling(&search, &aggs, &keys, 16 << 10, 512, false).unwrap();
        let [g] = &ran.groups[..] else { panic!("{} groups", ran.groups.len()) };
        assert_eq!(format!("{:?}", g.key), format!("{:?}", [one(1, 0), Value::Float(-0.0)]));
        assert_eq!(format!("{:?}", (&g.states[1].min, &g.states[2].max)), format!("{:?}", (Some(one(1, 0)), Some(Value::Float(-0.0)))));
        let Some(bitbm25::Sum::Exact(sum)) = &g.states[4].sum else { panic!("{:?}", g.states[4]) };
        assert_eq!((&sum.magnitude[..], sum.scale), (&[1u8][..], 0));
        assert_same(&ran.groups, &search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap(), "in memory");
    }

    /// A block with a search's words and no match (its rows excluded, or refused by a filter beside the
    /// words, or not a phrase) is none to a FILTER beside a collect by score.
    #[test]
    fn blocks_without_a_match_are_none() {
        let s = schema(&[(K::Int, false)]);
        // of the 40 blocks every second has no row that matches: excluded, below 0, or "b a"
        let row = |id: u64| {
            let (block, no) = (id / 64, id / 64 % 2 == 1);
            let text = if no && block % 3 == 0 { "b a" } else { "a b" };
            Row { id, texts: vec![Some(vec![text.into()])], values: vec![Value::Int(if no && block % 3 == 1 { -1 } else { id as i64 })], excluded: no && block % 3 == 2 }
        };
        let rows: Vec<Row> = (0..40 * 64).map(row).collect();
        let phrase = Pred::Leaf { field: 0, query: Query::Phrase(vec!["a".into(), "b".into()]), weight: bitbm25::Weighting::Bm25 };
        let cmp = |op, x| Pred::Filter(Filter::Cmp { col: 0, op, value: Value::Int(x) });
        let search = Search::new(vec![build_rows(&s, &rows)], Pred::And(vec![phrase, cmp(CmpOp::Ge, 0)])).unwrap();
        let aggs = [Agg::Collect { col: 0, order: vec![SortKey::Score], limit: None }, Agg::Filtered(Box::new(Agg::CountDistinct(0)), cmp(CmpOp::Lt, 1_000))];
        for (keys, third) in [(vec![], false), (vec![GroupKey::Column(0)], true)] {
            let whole = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let ran = spilling(&search, &aggs, &keys, 16 << 10, 512, false).unwrap();
            assert!(ran.spilled.is_some() && !whole.groups.is_empty());
            assert_same(&ran.groups, &whole, &format!("by {keys:?}, {third}"));
        }
    }

    /// Splitting ends for a key, and for a DISTINCT value, that is longer than the budget by itself.
    #[test]
    fn values_longer_than_the_budget() {
        let s = schema(&[(K::Keyword, false), (K::NumericAny, false), (K::Keyword, true), (K::Int, false)]);
        let kw = |id: u64| Value::Keyword(Cow::Owned(if id % 50 == 7 { "long ".repeat(20_000) + &(id % 3).to_string() } else { format!("short {}", id % 700) }.into_bytes()));
        let row = |id: u64| Row { id, texts: vec![None], values: vec![kw(id), Value::Numeric(Decimal::Finite { digits: id as i128 % 5, scale: 1 }), Value::Multi(Cow::Owned(vec![kw(id), kw(id + 1)])), Value::Int(id as i64)], excluded: false };
        let rows: Vec<Row> = (0..3_000).map(row).collect();
        let search = Search::new(rows.chunks(1_400).map(|c| build_rows(&s, c)).collect(), Pred::True).unwrap();
        let count = vec![Agg::Count(None), Agg::Max(3)];
        for (aggs, keys) in [
            (count.clone(), vec![GroupKey::Column(0)]),
            (count.clone(), vec![GroupKey::Column(0), GroupKey::Column(1)]),
            (count, vec![GroupKey::Column(2)]),
            (vec![Agg::CountDistinct(0), Agg::Facet(0), Agg::Facet(2)], vec![]),
            (vec![Agg::CountDistinct(3), Agg::Percentile { col: 0, fractions: vec![0.01, 0.5], cont: false }], vec![GroupKey::Column(1)]),
        ] {
            let whole = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap();
            let mut tapes = MemTapes::new(512);
            tapes.fail_in = Some(100_000); // (where splitting doesn't end)
            let Aggregated::Parts(mut parts) = search.aggregate_spilling(&aggs, &keys, 16 << 10, &mut AllVisible, &mut tapes).unwrap() else { panic!("it fitted") };
            let mut groups = Vec::new();
            while let Some(g) = parts.next_group(&mut tapes).unwrap_or_else(|e| panic!("{aggs:?} by {keys:?}: {e}")) {
                groups.push(g);
            }
            assert_same(&groups, &whole, &format!("{aggs:?} by {keys:?}"));
        }
    }

    /// A tape that ends before its last row, wherever, is an error: rows are never left out silently.
    #[test]
    fn a_tape_cut_short_is_an_error() {
        let s = kinds();
        let search = Search::new(vec![build_rows(&s, &rows(3, &s, 3_000))], Pred::True).unwrap();
        let few = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(100) });
        for (aggs, keys) in [(vec![Agg::Count(None)], vec![GroupKey::Column(8)]), (vec![Agg::Filtered(Box::new(Agg::CountDistinct(0)), few)], vec![]), (vec![Agg::Percentile { col: 1, fractions: vec![0.5], cont: true }], vec![])] {
            for ends_after in [0, 12 * 8, 24 * 20] {
                let mut tapes = MemTapes::new(512);
                tapes.ends_after = ends_after;
                let run = |tapes: &mut MemTapes| -> io::Result<usize> {
                    let Aggregated::Parts(mut parts) = search.aggregate_spilling(&aggs, &keys, 8 << 10, &mut AllVisible, tapes)? else { return Ok(0) };
                    let mut n = 0;
                    while parts.next_group(tapes)?.is_some() {
                        n += 1;
                    }
                    Ok(n)
                };
                let e = run(&mut tapes).expect_err("a part of the rows was taken for all of them");
                assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{aggs:?} by {keys:?}, {ends_after} bytes: {e:?}");
            }
        }
    }

    /// FILTERs alone can pass a small budget: with no row at all, matching or visible, there is one
    /// group without a key and none with one.
    #[test]
    fn no_row_is_an_answer() {
        struct Nothing;
        impl Visibility for Nothing {
            fn all_visible(&mut self, _: std::ops::RangeInclusive<u64>) -> bool {
                false
            }
            fn count_visible(&mut self, _: &[u64]) -> io::Result<u64> {
                Ok(0)
            }
        }
        let s = kinds();
        let search = |p| Search::new(vec![build_rows(&s, &rows(3, &s, 3_000))], p).unwrap();
        let filtered = |v| Agg::Filtered(Box::new(Agg::CountDistinct(0)), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(v) }));
        let aggs = [filtered(1), filtered(2), Agg::Count(None), Agg::Sum(3)];
        for (search, keys) in [(search(Pred::True), vec![]), (search(Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: Value::Int(1 << 40) })), vec![]), (search(Pred::True), vec![GroupKey::Column(4)])] {
            let mut tapes = MemTapes::new(512);
            let Aggregated::Whole(out) = search.aggregate_spilling(&aggs, &keys, 100, &mut Nothing, &mut tapes).unwrap() else { panic!("no whole output") };
            assert_eq!(out, search.aggregate_by(&aggs, &keys, usize::MAX, &mut Nothing).unwrap());
            assert_eq!(out.groups.len(), keys.is_empty() as usize);
            assert_eq!(tapes.left(), 0, "a tape is left open");
        }
    }

    /// Of a facet only the buckets asked for are made, the same first ones, and the NULLs' wherever it
    /// stands. The rows of the others are counted.
    #[test]
    fn facets_keep_their_top() {
        let s = kinds();
        let search = Search::new(vec![build_rows(&s, &rows(11, &s, 6_000))], Pred::True).unwrap();
        for col in [0u16, 9, 10, 12] {
            let aggs = [Agg::Count(None), Agg::Facet(col)];
            let all = search.aggregate_by(&aggs, &[], usize::MAX, &mut AllVisible).unwrap().groups[0].states[1].buckets.clone();
            for top in [0, 1, 5, 70] {
                let mut kept = 0;
                let (want, others): (Vec<_>, Vec<_>) = all.iter().cloned().partition(|b| {
                    kept += (b.0 != Value::Null) as usize;
                    b.0 == Value::Null || kept <= top
                });
                for budget in [8 << 10, 64 << 10, 4 << 20] {
                    let mut tapes = MemTapes::new(512);
                    let Aggregated::Parts(mut parts) = search.aggregate_spilling(&aggs, &[], budget, &mut AllVisible, &mut tapes).unwrap() else { continue };
                    parts.facet_top(1, top);
                    let g = parts.next_group(&mut tapes).unwrap().unwrap();
                    let what = format!("column {col}, {budget} bytes, the first {top}");
                    assert_eq!(g.states[1].buckets, want, "{what}");
                    assert_eq!(g.states[1].others, others.iter().map(|b| b.1).sum::<u64>(), "{what}");
                }
            }
        }
    }

    /// A failing tape fails the call it fails in with its own error, and an interrupt with
    /// `Interrupted`. Neither closes the tapes left.
    #[test]
    fn failures_are_the_hosts() {
        let s = kinds();
        let rows = rows(3, &s, 3_000);
        let few = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(100) });
        let aggs = [Agg::CountDistinct(0), Agg::Filtered(Box::new(Agg::Facet(10)), few), Agg::Percentile { col: 1, fractions: vec![0.5], cont: true }, Agg::Collect { col: 8, order: vec![SortKey::Score], limit: None }];
        let leaf = Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: bitbm25::Weighting::Bm25 };
        let search = Search::new(vec![build_rows(&s, &rows)], leaf).unwrap();
        let run = |search: &Search, tapes: &mut MemTapes| -> io::Result<usize> {
            let Aggregated::Parts(mut parts) = search.aggregate_spilling(&aggs, &[GroupKey::Column(4)], 16 << 10, &mut Third, tapes)? else { panic!("it fitted") };
            let mut n = 0;
            loop {
                match parts.next_group(tapes) {
                    Ok(Some(_)) => n += 1,
                    Ok(None) => return Ok(n),
                    Err(e) => {
                        assert!(parts.next_group(tapes).unwrap().is_none(), "a group after an error");
                        return Err(e);
                    }
                }
            }
        };
        let mut tapes = MemTapes::new(512);
        assert_eq!(run(&search, &mut tapes).unwrap(), 3);
        let mut failed = 0;
        for call in (1..).step_by(13) {
            let mut tapes = MemTapes::new(512);
            tapes.fail_in = Some(call);
            match run(&search, &mut tapes) {
                Ok(n) => {
                    assert!(n == 3 && tapes.fail_in.is_some(), "call {call} failed, and nobody said so");
                    break;
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::StorageFull, "call {call}: {e:?}"),
            }
            failed += 1;
        }
        assert!(failed > 20, "{failed} calls failed");
        let mut stopped = 0;
        for asks in 0.. {
            let left = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(asks));
            // (it says so once: the engine remembers)
            let of = left.clone();
            let search = search.clone().interrupt(move || of.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) == 0);
            match run(&search, &mut MemTapes::new(512)) {
                Ok(n) => {
                    assert!(n == 3 && left.load(std::sync::atomic::Ordering::Relaxed) <= asks, "ask {asks} said stop, and it went on");
                    break;
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::Interrupted, "after {asks} asks: {e:?}"),
            }
            stopped += 1;
        }
        assert!(stopped > 5, "stopped {stopped} times");
    }
}
