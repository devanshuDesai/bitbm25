//! Piece 7, Covering (`docs/superpowers/specs/2026-12-03-covering-design.md`): conformance through
//! the public API, against the oracle.

use std::borrow::Cow;
use std::sync::Arc;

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
    Schema::new(SchemaId { base: 7, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect())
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
    fn numeric_any_only_inside_a_range() {
        // a bare NumericAny column is refused with the schema (no segment could be read back)
        let s = schema(&[(K::NumericAny, false), (K::Range(Box::new(K::NumericAny)), false)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        assert!(Builder::new(o).is_err());
        let mut o = BuildOptions::default();
        o.schema = Some(schema(&[(K::Range(Box::new(K::Range(Box::new(K::Int)))), false)]));
        assert!(Builder::new(o).is_err(), "a range of ranges could not be read back");
        let s = schema(&[(K::Range(Box::new(K::NumericAny)), false)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        let mut b = Builder::new(o).unwrap();
        let one = Value::Numeric(Decimal::Finite { digits: 15, scale: 1 });
        assert!(b.add_row(1, &[None], &[one.clone()]).is_err(), "a bare numeric in a numrange column is refused");
        let r = Value::Range(Box::new(bitbm25::RangeValue { lower: one, upper: Value::Numeric(Decimal::Finite { digits: 200, scale: 2 }), flags: Default::default() }));
        b.add_row(1, &[None], &[r]).unwrap();
        let _ = Cow::<[u8]>::Borrowed(&[]);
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
        match next() % 4 {
            0 => Pred::True,
            1 => Pred::Leaf { field: 0, query: Query::Term(format!("t{}", next() % 5)), weight: Weighting::Bm25 },
            2 => Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: Value::Int(0) }),
            _ => Pred::Not(Box::new(Pred::Filter(Filter::IsNull(7)))),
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

    fn written(s: &Schema, rows: &[Row]) -> Vec<u8> {
        let mut out = Vec::new();
        builder_of(s, rows).write_to(&mut out).unwrap();
        out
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
        let seg = Segment::from_bytes(Arc::new(Aligned(bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect(), bytes.len()))).unwrap();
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
