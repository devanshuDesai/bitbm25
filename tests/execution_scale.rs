//! Piece 5, execution and scale (`docs/superpowers/specs/2026-12-04-execution-scale-design.md`):
//! the engine's accessors for the host — scan counters, a cursor's buffered hits and sized first
//! refill, row locations and covered values, a segment's key bounds and the segments a search
//! skips by them — through the public API.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use bitbm25::oracle;
use bitbm25::{AllVisible, Agg, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, Decimal, FieldSpec, Filter, Part, Pred, Query, RowAt, ScanCounters, Schema, SchemaId, Search, Segment, SortKey, TextValue, Value, Weighting};

fn schema() -> Schema {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true; // phrases
    Schema::new(SchemaId { base: 5, paths: 0 }, vec![f], vec![ColumnSpec::new(ColumnKind::Int, false)])
}

/// One segment of `rows` (text, `n`), ids 0.. in order: a text field and an `Int` column `n`.
fn seg(rows: &[(&str, Option<i64>)]) -> Segment {
    seg_from(0, rows)
}

fn seg_from(first: u64, rows: &[(&str, Option<i64>)]) -> Segment {
    let mut o = BuildOptions::default();
    o.schema = Some(schema());
    let mut b = Builder::new(o).unwrap();
    for (i, (text, n)) in rows.iter().enumerate() {
        b.add_row(first + i as u64, &[Some(TextValue::One(text))], &[n.map_or(Value::Null, Value::Int)]).unwrap();
    }
    b.finish().unwrap()
}

fn part(s: Segment) -> Part {
    Part::new(s, None)
}

fn leaf(t: &str) -> Pred {
    Pred::Leaf { field: 0, query: Query::Term(t.into()), weight: Weighting::Bm25 }
}

fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
    h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
}

mod counters {
    use super::*;

    #[test]
    fn counters_off_by_default() {
        let rows: Vec<(&str, Option<i64>)> = (0..100).map(|_| ("a", Some(1))).collect();
        let mut c = Search::new(vec![part(seg(&rows))], Query::Term("a".into())).unwrap().cursor();
        for _ in 0..10 {
            c.next().unwrap().unwrap();
        }
        assert_eq!(c.counters(), ScanCounters::default());
    }

    #[test]
    fn counters_count_blocks() {
        // equal lengths keep insertion order; block 0 scores higher than block 1
        let rows: Vec<(&str, Option<i64>)> = (0..128).map(|i| (if i < 64 { "a a a" } else { "a b c" }, Some(0))).collect();
        let mut c = Search::new(vec![part(seg(&rows))], Query::Term("a".into())).unwrap().with_counters().cursor();
        for _ in 0..10 {
            c.next().unwrap().unwrap();
        }
        let n = c.counters();
        assert_eq!(n.searches, 1, "{n:?}");
        assert_eq!(n.segments, 1, "{n:?}");
        assert_eq!(n.blocks_scored + n.blocks_skipped_by_bound, 2, "{n:?}");
        assert!(n.blocks_scored >= 1, "{n:?}");
        assert_eq!(n.rows_scored, 64 * n.blocks_scored, "{n:?}");
    }

    #[test]
    fn counters_segments_pruned() {
        let low: Vec<(&str, Option<i64>)> = (0..10).map(|i| ("a", Some(i))).collect();
        let high: Vec<(&str, Option<i64>)> = (10..20).map(|i| ("a", Some(i))).collect();
        let parts = vec![part(seg_from(0, &low)), part(seg_from(10, &high))];
        let p = Pred::And(vec![leaf("a"), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Ge, value: Value::Int(10) })]);
        let s = Search::new(parts, p).unwrap().with_counters();
        assert_eq!(s.count(&mut AllVisible).unwrap(), 10);
        let n = s.counters();
        assert_eq!((n.segments_pruned, n.segments, n.searches), (1, 1, 1), "{n:?}");
    }

    #[test]
    fn counters_blocks_skipped_by_filter() {
        let rows: Vec<(&str, Option<i64>)> = (0..128).map(|i| ("a", Some(i64::from(i >= 64)))).collect();
        let p = Pred::And(vec![leaf("a"), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(1) })]);
        let s = Search::new(vec![part(seg(&rows))], p).unwrap().with_counters();
        assert_eq!(s.count(&mut AllVisible).unwrap(), 64);
        let n = s.counters();
        assert_eq!(n.blocks_skipped_by_filter, 1, "{n:?}");
        assert_eq!((n.blocks_scored, n.rows_scored), (1, 64), "{n:?}");
    }

    #[test]
    fn counters_column_limit() {
        // ordered by `n` = the id: block 0's first 10 rows fill the top 10, its other 54 sort after
        // the 10th and are ruled out unscored; block 1 sorts after it whole (its summary)
        let rows: Vec<(&str, Option<i64>)> = (0..128).map(|i| ("a", Some(i))).collect();
        let s = Search::new(vec![part(seg(&rows))], Query::Term("a".into())).unwrap().order(vec![SortKey::Column { col: 0, desc: false, nulls_first: false }]).unwrap().with_counters();
        assert_eq!(s.top_k(10).unwrap().iter().map(|h| h.0).collect::<Vec<_>>(), (0..10).collect::<Vec<u64>>());
        let n = s.counters();
        assert_eq!((n.blocks_scored, n.rows_scored, n.blocks_skipped_by_bound), (1, 10, 1), "{n:?}");
    }

    #[test]
    fn counters_after_count_and_aggregate() {
        let rows: Vec<(&str, Option<i64>)> = (0..300).map(|i| (if i % 3 == 0 { "a b" } else { "b c" }, Some(i))).collect();
        let s = Search::new(vec![part(seg(&rows))], Query::Term("a".into())).unwrap().with_counters();
        assert_eq!(s.count(&mut AllVisible).unwrap(), 100);
        let n = s.counters();
        // one term, nothing excluded, every row visible: the count is the term's df, no block read
        assert_eq!((n.searches, n.segments, n.rows_scored), (1, 1, 0), "{n:?}");
        let s = Search::new(vec![part(seg(&rows))], Query::Term("a".into())).unwrap().with_counters();
        let out = s.aggregate(&[Agg::Count(None)], &[], &mut AllVisible).unwrap();
        assert_eq!(out.groups.len(), 1);
        assert_eq!(s.counters().searches, 1, "{:?}", s.counters());
    }

    #[test]
    fn counters_leave_answers() {
        let docs = oracle::corpus(5000, 7, 30);
        let build = |range: std::ops::Range<usize>| {
            let mut o = BuildOptions::default();
            o.schema = Some(schema());
            let mut b = Builder::new(o).unwrap();
            for i in range {
                b.add_row(i as u64, &[Some(TextValue::One(&docs[i]))], &[Value::Int(i as i64 % 17)]).unwrap();
            }
            part(b.finish().unwrap())
        };
        let parts = vec![build(0..2500), build(2500..5000)];
        let mut ran = 0;
        for q in 0..50 {
            let query = oracle::random_query(7 + q, 2);
            let p = if q % 2 == 0 { Pred::Leaf { field: 0, query: query.clone(), weight: Weighting::Bm25 } } else { Pred::And(vec![Pred::Leaf { field: 0, query: query.clone(), weight: Weighting::Bm25 }, Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(9) })]) };
            let Ok(plain) = Search::new(parts.clone(), p.clone()) else { continue };
            let counted = Search::new(parts.clone(), p.clone()).unwrap().with_counters();
            let take = |s: Search| -> Vec<(u64, f32)> { s.cursor().take(25).map(|r| r.unwrap()).collect() };
            assert_eq!(bits(&take(plain.clone())), bits(&take(counted.clone())), "{p:?}");
            assert_eq!(plain.count(&mut AllVisible).unwrap(), counted.count(&mut AllVisible).unwrap(), "{p:?}");
            assert!(counted.counters().searches >= 2, "{p:?}");
            ran += 1;
        }
        assert!(ran >= 40, "{ran} of 50 queries ran");
    }
}

mod accessors {
    use super::*;

    /// `n` rows all matching `a`, lengths varying so scores differ, `n` = the id mod 97.
    fn many(n: usize) -> Vec<Part> {
        let texts: Vec<String> = (0..n).map(|i| format!("a{}", " x".repeat(i % 7))).collect();
        let rows: Vec<(&str, Option<i64>)> = texts.iter().enumerate().map(|(i, t)| (t.as_str(), Some(i as i64 % 97))).collect();
        vec![part(seg(&rows))]
    }

    fn a() -> Query {
        Query::Term("a".into())
    }

    #[test]
    fn buffered_never_refills() {
        let mut c = Search::new(many(1000), a()).unwrap().with_counters().cursor();
        for _ in 0..3 {
            c.next().unwrap().unwrap();
        }
        assert_eq!(c.buffered(), 7);
        assert_eq!(c.counters().searches, 1);
        assert_eq!(c.buffered(), 7, "asking twice reads nothing");
        assert_eq!(c.counters().searches, 1);
    }

    #[test]
    fn cursor_from_first_refill() {
        let pull = |c: bitbm25::Cursor, n: usize| -> (Vec<(u64, f32)>, u64) {
            let mut c = c;
            let hits: Vec<(u64, f32)> = c.by_ref().take(n).map(|r| r.unwrap()).collect();
            (hits, c.counters().searches)
        };
        let search = || Search::new(many(1000), a()).unwrap().with_counters();
        let (plain, n) = pull(search().cursor(), 100);
        assert_eq!(n, 5, "10, 20, 40, 80, 160");
        let (sized, n) = pull(search().cursor_from(100), 100);
        assert_eq!(n, 1);
        assert_eq!(bits(&plain), bits(&sized));
        let (more, n) = pull(search().cursor_from(100), 101);
        assert_eq!(n, 2);
        assert_eq!(bits(&more[..100]), bits(&plain));
        // a column-ordered cursor (refills by tuple)
        let ordered = || search().order(vec![SortKey::Column { col: 0, desc: false, nulls_first: false }]).unwrap();
        let (by_col, n) = pull(ordered().cursor_from(100), 100);
        assert_eq!(n, 1);
        let (want, _) = pull(ordered().cursor(), 100);
        assert_eq!(bits(&by_col), bits(&want));
        // a first refill of 0 still yields
        assert_eq!(pull(search().cursor_from(0), 3).0.len(), 3);
    }

    fn typed_schema(cols: usize) -> Schema {
        let kinds = [ColumnKind::Int, ColumnKind::Keyword, ColumnKind::Float, ColumnKind::Numeric { scale: 2 }, ColumnKind::Bool, ColumnKind::Date, ColumnKind::Timestamp, ColumnKind::Uuid];
        Schema::new(SchemaId { base: 9, paths: cols as u32 }, vec![FieldSpec::new(Analyzer::whitespace())], kinds[..cols].iter().map(|k| ColumnSpec::new(k.clone(), false)).collect())
    }

    fn typed_row(i: u64) -> Vec<Value<'static>> {
        let null = |v: Value<'static>| if i % 5 == 4 { Value::Null } else { v };
        let float = match i % 7 {
            0 => -0.0,
            1 => f64::NAN,
            2 => f64::INFINITY,
            _ => i as f64 / 3.0,
        };
        vec![
            null(Value::Int(i as i64 - 50)),
            null(Value::Keyword(Cow::Owned(format!("k{}", i % 13).into_bytes()))),
            null(Value::Float(float)),
            null(Value::Numeric(Decimal::Finite { digits: i as i128 * 7 - 300, scale: 2 })),
            null(Value::Bool(i % 2 == 0)),
            null(Value::Date(i as i32 * 30 - 1000)),
            null(Value::Time(i as i64 * 3_600_000_000)),
            null(Value::Uuid([i as u8; 16])),
        ]
    }

    fn typed_part(s: &Schema, ids: std::ops::Range<u64>) -> Part {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for i in ids {
            let text = format!("a{}", " x".repeat(i as usize % 5));
            b.add_row(i, &[Some(TextValue::One(&text))], &typed_row(i)[..s.columns.len()]).unwrap();
        }
        part(b.finish().unwrap())
    }

    /// Equal as stored: floats by bits (`-0.0` kept), any NaN as the one NaN.
    fn same(got: &Value<'static>, want: &Value<'static>) -> bool {
        match (got, want) {
            (Value::Float(g), Value::Float(w)) if w.is_nan() => g.is_nan(),
            (Value::Float(g), Value::Float(w)) => g.to_bits() == w.to_bits(),
            _ => got == want,
        }
    }

    fn check(id: u64, got: &[Value<'static>], want: &[Value<'static>]) {
        assert_eq!(got.len(), want.len(), "row {id}");
        for (c, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(same(g, w), "row {id} column {c}: {g:?}, want {w:?}");
        }
    }

    const ALL: [u16; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

    #[test]
    fn values_equal_rows() {
        let s = typed_schema(8);
        let mut c = Search::new(vec![typed_part(&s, 0..300)], a()).unwrap().with_rows().cursor();
        let mut n = 0;
        while let Some(hit) = c.next() {
            let (id, _) = hit.unwrap();
            check(id, &c.values(&ALL).unwrap(), &typed_row(id));
            let at = c.row().expect("a location");
            check(id, &c.values_at(at, &ALL).unwrap(), &typed_row(id));
            check(id, &c.values(&[6, 0]).unwrap(), &[typed_row(id)[6].clone(), typed_row(id)[0].clone()]);
            n += 1;
        }
        assert_eq!(n, 300, "every row, through several refills");
    }

    #[test]
    fn values_across_parts() {
        // the older part was built before column 1 existed
        let (old, new) = (typed_schema(1), typed_schema(2));
        let parts = vec![typed_part(&old, 0..100), typed_part(&new, 100..200)];
        let mut c = Search::in_schema(Arc::new(new), parts, a()).unwrap().with_rows().cursor();
        let mut n = 0;
        while let Some(hit) = c.next() {
            let (id, _) = hit.unwrap();
            let want = if id < 100 { vec![typed_row(id)[0].clone(), Value::Null] } else { typed_row(id)[..2].to_vec() };
            check(id, &c.values(&[0, 1]).unwrap(), &want);
            n += 1;
        }
        assert_eq!(n, 200);
    }

    #[test]
    fn values_without_locations_refused() {
        let mut c = Search::new(many(20), a()).unwrap().cursor();
        c.next().unwrap().unwrap();
        let e = c.values(&[0]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        match bitbm25::diagnostic(&e) {
            Some(bitbm25::Diagnostic::Refused { id, .. }) => assert_eq!(*id, "values-without-locations"),
            d => panic!("{d:?}"),
        }
        assert_eq!(c.row(), None);
    }

    #[test]
    fn for_each_at_locations() {
        let s = typed_schema(8);
        let parts = vec![typed_part(&s, 0..150), typed_part(&s, 150..300)];
        let search = Search::new(parts, Pred::And(vec![leaf("a"), Pred::Filter(Filter::Cmp { col: 4, op: CmpOp::Eq, value: Value::Bool(true) })])).unwrap();
        let mut seen: HashMap<u64, RowAt> = HashMap::new();
        search
            .for_each_at(|id, at| {
                assert!(seen.insert(id, at).is_none(), "{id} twice");
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(seen.len() as u64, search.count(&mut AllVisible).unwrap());
        let mut c = search.clone().with_rows().cursor();
        while let Some(hit) = c.next() {
            let (id, _) = hit.unwrap();
            check(id, &search.values_at(seen[&id], &ALL).unwrap(), &typed_row(id));
            check(id, &c.values(&ALL).unwrap(), &typed_row(id));
        }
        // Break stops it
        let mut n = 0;
        search
            .for_each_at(|_, _| {
                n += 1;
                if n == 5 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            })
            .unwrap();
        assert_eq!(n, 5);
    }

    /// A parallel scan's participant searches one part at a time with the collection's statistics
    /// (`with_stats`): its rows' locations, placed among every part (`RowAt::among`), read as the
    /// whole search's do, and its tuples merge in the whole search's order (`SortTuple::cmp_in`).
    #[test]
    fn one_part_at_a_time() {
        let s = typed_schema(8);
        let parts = vec![typed_part(&s, 0..150), typed_part(&s, 150..300), typed_part(&s, 300..420)];
        let whole = Search::new(parts.clone(), a()).unwrap();
        let stats = whole.stats().unwrap();
        let keys = vec![SortKey::Score];
        let mut want = whole.clone().order(keys.clone()).unwrap().cursor_from(usize::MAX);
        let mut want_rows = Vec::new();
        while let Some(hit) = want.next() {
            want_rows.push((hit.unwrap(), want.tuple().cloned().unwrap()));
        }
        let mut got = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            let mut c = Search::new(vec![p.clone()], a()).unwrap().with_stats(stats.clone()).with_rows().order(keys.clone()).unwrap().cursor_from(usize::MAX);
            while let Some(hit) = c.next() {
                let h = hit.unwrap();
                let at = c.row().unwrap().among(i as u32);
                check(h.0, &whole.values_at(at, &ALL).unwrap(), &typed_row(h.0));
                got.push((h, c.tuple().cloned().unwrap()));
            }
        }
        got.sort_by(|x, y| x.1.cmp_in(&keys, &y.1));
        assert_eq!(bits(&got.iter().map(|g| g.0).collect::<Vec<_>>()), bits(&want_rows.iter().map(|w| w.0).collect::<Vec<_>>()));
        // no keys: the score order
        assert!(got.windows(2).all(|w| w[0].1.cmp_in(&[], &w[1].1).is_lt()));
    }

    #[test]
    fn locations_leave_answers() {
        let docs = oracle::corpus(5000, 7, 30);
        let build = |range: std::ops::Range<usize>| {
            let mut o = BuildOptions::default();
            o.schema = Some(schema());
            let mut b = Builder::new(o).unwrap();
            for i in range {
                b.add_row(i as u64, &[Some(TextValue::One(&docs[i]))], &[Value::Int(i as i64 % 17)]).unwrap();
            }
            part(b.finish().unwrap())
        };
        let parts = vec![build(0..2500), build(2500..5000)];
        let mut ran = 0;
        for q in 0..50 {
            let query = oracle::random_query(11 + q, 2);
            let one = Pred::Leaf { field: 0, query: query.clone(), weight: Weighting::Bm25 };
            // the general path: an OR with a filter is no fused leaf
            let tree = Pred::Or(vec![one.clone(), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(3) })]);
            for (p, ordered) in [(one, false), (tree.clone(), false), (tree, true)] {
                let Ok(plain) = Search::new(parts.clone(), p.clone()) else { continue };
                let order = |s: Search| if ordered { s.order(vec![SortKey::Column { col: 0, desc: true, nulls_first: false }, SortKey::Score]).unwrap() } else { s };
                let take = |s: Search| -> Vec<(u64, f32)> { order(s).cursor().take(30).map(|r| r.unwrap()).collect() };
                let located = Search::new(parts.clone(), p.clone()).unwrap().with_rows();
                assert_eq!(bits(&take(plain)), bits(&take(located.clone())), "{p:?} ordered {ordered}");
                let mut c = order(located).cursor();
                for _ in 0..30 {
                    let Some(hit) = c.next() else { break };
                    let (id, _) = hit.unwrap();
                    assert_eq!(c.values(&[0]).unwrap(), vec![Value::Int(id as i64 % 17)], "{p:?} row {id}");
                }
                ran += 1;
            }
        }
        assert!(ran >= 120, "{ran} of 150 searches ran");
        // every match scores alike (a constant leaf and a filter): the lowest ids, kept unranked
        let word = docs[3].split_whitespace().next().unwrap().to_string();
        let uniform = || Pred::And(vec![Pred::Leaf { field: 0, query: Query::Term(word.clone()), weight: Weighting::Constant(1.0) }, Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(3) })]);
        let want: Vec<(u64, f32)> = Search::new(parts.clone(), uniform()).unwrap().cursor().take(40).map(|r| r.unwrap()).collect();
        assert!(!want.is_empty());
        let mut c = Search::new(parts.clone(), uniform()).unwrap().with_rows().cursor();
        for &(id, score) in &want {
            assert_eq!(c.next().unwrap().unwrap(), (id, score));
            assert_eq!(c.values(&[0]).unwrap(), vec![Value::Int(3)], "row {id}");
        }
    }
}

mod bounds {
    use super::*;
    use bitbm25::oracle::Row;
    use bitbm25::ColumnBounds;
    use std::cmp::Ordering;
    use std::collections::HashSet;

    /// A text field and the columns `n` (Int), `k` (Keyword) and `f` (Float).
    fn schema3() -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId { base: 6, paths: 0 }, vec![f], [ColumnKind::Int, ColumnKind::Keyword, ColumnKind::Float].into_iter().map(|k| ColumnSpec::new(k, false)).collect())
    }

    fn kw(k: &[u8]) -> Value<'static> {
        Value::Keyword(Cow::Owned(k.to_vec()))
    }

    type Keys<'a> = (Option<i64>, Option<&'a [u8]>, Option<f64>);

    /// One segment of rows `(n, k, f)` of `schema3`, every text `"a"`, ids 0.. in order.
    fn seg3(rows: &[Keys]) -> Segment {
        let mut o = BuildOptions::default();
        o.schema = Some(schema3());
        let mut b = Builder::new(o).unwrap();
        for (i, &(n, k, f)) in rows.iter().enumerate() {
            b.add_row(i as u64, &[Some(TextValue::One("a"))], &[n.map_or(Value::Null, Value::Int), k.map_or(Value::Null, kw), f.map_or(Value::Null, Value::Float)]).unwrap();
        }
        b.finish().unwrap()
    }

    /// `rows` of `s` as one part, its excluded rows left out.
    fn build_rows(s: &Schema, rows: &[&Row]) -> Part {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let els: Vec<Vec<&str>> = r.texts.iter().map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
            let texts: Vec<Option<TextValue>> = r.texts.iter().zip(&els).map(|(t, e)| t.as_ref().map(|_| TextValue::Many(e))).collect();
            b.add_row(r.id, &texts, &r.values).unwrap();
        }
        let seg = b.finish().unwrap();
        let gone: HashSet<u64> = rows.iter().filter(|r| r.excluded).map(|r| r.id).collect();
        let ex = seg.exclude(None, |id| gone.contains(&id)).unwrap();
        Part::new(seg, Some(ex))
    }

    #[test]
    fn column_bounds_cases() {
        // n: 7, a block all NULL, then 3 and 5 (three blocks); k NULL throughout; f 1.0 and NaN
        let rows: Vec<Keys> = (0..192)
            .map(|i| {
                let n = match i / 64 {
                    0 => Some(7),
                    1 => None,
                    _ => Some(3 + 2 * (i % 2)),
                };
                (n, None, Some(if i % 2 == 0 { 1.0 } else { f64::NAN }))
            })
            .collect();
        let s = seg3(&rows);
        assert_eq!(s.column_bounds(0), ColumnBounds { min_max: Some((Value::Int(3), Value::Int(7))), nulls: true });
        assert_eq!(s.column_bounds(1), ColumnBounds { min_max: None, nulls: true }, "all NULL");
        let f = s.column_bounds(2);
        assert!(!f.nulls, "{f:?}");
        let (lo, hi) = f.min_max.expect("non-NULL floats");
        assert_eq!(lo, Value::Float(1.0));
        assert!(matches!(hi, Value::Float(x) if x.is_nan()), "{hi:?}: NaN sorts greatest");
        // none NULL; keywords by their bytes
        let ks: [&[u8]; 4] = [b"b", b"B", "é".as_bytes(), b"a"];
        let s = seg3(&(0..100).map(|i| (Some(i as i64 + 1), Some(ks[i % 4]), Some(-0.5))).collect::<Vec<_>>());
        assert_eq!(s.column_bounds(0), ColumnBounds { min_max: Some((Value::Int(1), Value::Int(100))), nulls: false });
        assert_eq!(s.column_bounds(1), ColumnBounds { min_max: Some((kw(b"B"), kw("é".as_bytes()))), nulls: false });
        // a column the segment lacks is NULL in every row
        assert_eq!(s.column_bounds(3), ColumnBounds { min_max: None, nulls: true });
        assert_eq!(s.column_bounds(u16::MAX), ColumnBounds { min_max: None, nulls: true });
        assert_eq!(seg(&[("a", Some(1))]).column_bounds(1), ColumnBounds { min_max: None, nulls: true });
        // asked again: the same (computed once)
        assert_eq!(s.column_bounds(0), s.column_bounds(0));
        // read in place: the same values, borrowed
        for c in [0, 1, 3, u16::MAX] {
            let (kept, read) = (s.column_bounds(c), s.column_bounds_in_place(c, &|| false).unwrap());
            assert_eq!((kept.min_max, kept.nulls), (read.min_max.map(|(lo, hi)| (lo.into_owned(), hi.into_owned())), read.nulls), "column {c}");
        }
    }

    /// Filter `f` over one segment on the leaf path (`a` and `f`) and on the general path (`a OR
    /// b`, and `f`; ranked and counted): its matches, the same on each, and whether it settled the
    /// segment FALSE or UNKNOWN (skipped), alike on each; with the leaf path's count's counters.
    fn settle(seg: &Segment, f: Filter) -> (u64, bool, ScanCounters) {
        let one = Search::new(vec![part(seg.clone())], Pred::And(vec![leaf("a"), Pred::Filter(f.clone())])).unwrap().with_counters();
        assert_eq!(one.plan_kind(), "leaf");
        let n = one.count(&mut AllVisible).unwrap();
        let c = one.counters();
        assert_eq!(c.segments + c.segments_pruned, 1, "{f:?}: {c:?}");
        let tree = || Search::new(vec![part(seg.clone())], Pred::And(vec![Pred::Or(vec![leaf("a"), leaf("b")]), Pred::Filter(f.clone())])).unwrap().with_counters();
        let ranked = tree();
        assert_eq!(ranked.plan_kind(), "tree");
        assert_eq!(ranked.top_k(1000).unwrap().len() as u64, n, "{f:?}");
        let counted = tree();
        assert_eq!(counted.count(&mut AllVisible).unwrap(), n, "{f:?}");
        for t in [ranked.counters(), counted.counters()] {
            assert_eq!((t.segments_pruned, t.segments), (c.segments_pruned, c.segments), "{f:?}: {t:?}");
        }
        (n, c.segments_pruned == 1, c)
    }

    fn kept(seg: &Segment, f: Filter) -> (u64, bool) {
        let (n, pruned, _) = settle(seg, f);
        (n, pruned)
    }

    #[test]
    fn segment_keep_arms() {
        let n = |op, v: i64| Filter::Cmp { col: 0, op, value: Value::Int(v) };
        let is_in = |col, values: Vec<Value<'static>>| Filter::In { col, values };
        let prefix = |p: &[u8]| Filter::Prefix { col: 1, prefix: p.to_vec() };
        let ints = |v: &[i64]| v.iter().map(|&x| Value::Int(x)).collect::<Vec<_>>();

        // keys [10, 20]
        let keys = seg3(&(10..=20).map(|v| (Some(v), None, None)).collect::<Vec<_>>());
        assert_eq!(kept(&keys, Filter::IsNull(0)), (0, true));
        assert_eq!(kept(&keys, is_in(0, ints(&[1, 2, 3]))), (0, true));
        assert_eq!(kept(&keys, is_in(0, vec![Value::Null, Value::Int(1)])), (0, true), "a NULL in the list lies outside");
        assert_eq!(kept(&keys, is_in(0, ints(&[1, 15]))), (1, false));
        assert_eq!(kept(&keys, is_in(0, vec![])), (0, true), "an empty list is FALSE in every row");
        assert_eq!(kept(&keys, n(CmpOp::Gt, 20)), (0, true));
        let (m, pruned, c) = settle(&keys, n(CmpOp::Ge, 10));
        assert_eq!((m, pruned, c.rows_scored), (11, false, 0), "TRUE in every row: kept whole, no block test");

        // the same keys and some NULL ones: FALSE in every non-NULL row, UNKNOWN in the rest
        let mixed = seg3(&(10..=20).map(Some).chain([None; 5]).map(|v| (v, None, None)).collect::<Vec<_>>());
        assert_eq!(kept(&mixed, n(CmpOp::Gt, 20)), (0, true));
        assert_eq!(kept(&mixed, n(CmpOp::Lt, 10)), (0, true));
        assert_eq!(kept(&mixed, is_in(0, ints(&[1, 30]))), (0, true));
        assert_eq!(kept(&mixed, Filter::IsNull(0)), (5, false));
        let (m, pruned, c) = settle(&mixed, n(CmpOp::Ge, 10));
        assert!((m, pruned) == (11, false) && c.rows_scored > 0, "not TRUE in the NULL rows: read by blocks: {c:?}");

        // keywords ["ac", "az"], by their bytes
        let words = seg3(&[(None, Some(&b"ac"[..]), None), (None, Some(b"ak"), None), (None, Some(b"az"), None)]);
        assert_eq!(kept(&words, prefix(b"ab")), (0, true));
        assert_eq!(kept(&words, prefix(b"a")), (3, false));
        assert_eq!(kept(&words, prefix(b"")), (3, false));
        assert_eq!(kept(&words, prefix(b"az")), (1, false));
        assert_eq!(kept(&words, prefix(b"aza")), (0, true));
        assert_eq!(kept(&words, prefix(b"b")), (0, true));
        assert_eq!(kept(&words, prefix(b"\xff")), (0, true));
        assert_eq!(kept(&words, is_in(1, vec![kw(b"ab"), kw(b"b")])), (0, true));
        assert_eq!(kept(&words, is_in(1, vec![kw(b"ab"), kw(b"ak")])), (1, false));

        // a segment whose keys are all NULL
        let nulls = seg3(&vec![(None, None, None); 100]);
        let (m, pruned, c) = settle(&nulls, Filter::IsNull(0));
        assert_eq!((m, pruned, c.rows_scored, c.blocks_skipped_by_filter), (100, false, 0, 0), "IS NULL kept whole, no block test: {c:?}");
        assert_eq!(kept(&nulls, n(CmpOp::Eq, 5)), (0, true));
        assert_eq!(kept(&nulls, n(CmpOp::Ne, 5)), (0, true));
        assert_eq!(kept(&nulls, is_in(0, ints(&[5]))), (0, true));
        assert_eq!(kept(&nulls, prefix(b"")), (0, true));

        // floats [1.0, NaN]: in Postgres's order every float lies inside
        let floats = seg3(&[(None, None, Some(1.0)), (None, None, Some(1.5)), (None, None, Some(f64::NAN))]);
        let fl = |v: &[f64]| v.iter().map(|&x| Value::Float(x)).collect::<Vec<_>>();
        assert_eq!(kept(&floats, is_in(2, fl(&[f64::NAN]))), (1, false));
        assert_eq!(kept(&floats, is_in(2, fl(&[2.0]))), (0, false));
        assert_eq!(kept(&floats, is_in(2, fl(&[5.0e300]))), (0, false));
        assert_eq!(kept(&floats, is_in(2, fl(&[f64::INFINITY]))), (0, false));
        assert_eq!(kept(&floats, is_in(2, fl(&[0.5, -0.0]))), (0, true));
        assert_eq!(kept(&floats, Filter::Cmp { col: 2, op: CmpOp::Gt, value: Value::Float(f64::NAN) }), (0, true));
    }

    #[test]
    fn search_tree_skips_segments() {
        let s = schema3();
        let words = ["a", "b", "a b", "a a b", "b c", "c a", "a b b"];
        let rows: Vec<Row> = (0..20u64).map(|i| Row { id: i, texts: vec![Some(vec![words[i as usize % words.len()].to_string()])], values: vec![Value::Int(i as i64), Value::Null, Value::Null], excluded: false }).collect();
        let refs: Vec<&Row> = rows.iter().collect();
        let parts = vec![build_rows(&s, &refs[..10]), build_rows(&s, &refs[10..])];
        let p = Pred::And(vec![Pred::Or(vec![leaf("a"), leaf("b")]), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Ge, value: Value::Int(10) })]);
        let search = || Search::new(parts.clone(), p.clone()).unwrap().with_counters();
        assert_eq!(search().plan_kind(), "tree");
        // statistics from every segment, the skipped one too: the oracle's over all 20 rows
        let want = oracle::search_mass(&rows, &s, &p, &[]);
        assert_eq!(want.len(), 10);
        let ranked = search();
        let got = ranked.top_k(100).unwrap();
        oracle::check_ranking_mass(&got, &want, 100).unwrap();
        let c = ranked.counters();
        assert_eq!((c.segments_pruned, c.segments, c.searches), (1, 1, 1), "{c:?}");
        // a cursor: each refill skips it
        let mut cur = search().cursor();
        let streamed: Vec<(u64, f32)> = cur.by_ref().map(|h| h.unwrap()).collect();
        assert_eq!(bits(&streamed), bits(&got));
        let c = cur.counters();
        assert!(c.searches >= 2 && (c.segments_pruned, c.segments) == (c.searches, c.searches), "{c:?}");
        // a column order (by full sort tuples)
        let by_n = search().order(vec![SortKey::Column { col: 0, desc: true, nulls_first: false }]).unwrap();
        assert_eq!(by_n.top_k(3).unwrap().iter().map(|h| h.0).collect::<Vec<_>>(), [19, 18, 17]);
        assert_eq!((by_n.counters().segments_pruned, by_n.counters().segments), (1, 1));
        // a count
        let counted = search();
        assert_eq!(counted.count(&mut AllVisible).unwrap(), 10);
        assert_eq!((counted.counters().segments_pruned, counted.counters().segments), (1, 1));
    }

    /// Postgres's order of two non-NULL values of the kinds clustered here: NaN greatest.
    fn pg_order(a: &Value, b: &Value) -> Ordering {
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => x.cmp(y),
            (Value::Keyword(x), Value::Keyword(y)) => x.cmp(y),
            (Value::Float(x), Value::Float(y)) => x.partial_cmp(y).unwrap_or_else(|| x.is_nan().cmp(&y.is_nan())),
            _ => unreachable!("{a:?} {b:?}"),
        }
    }

    #[test]
    fn pruning_leaves_answers() {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        let kinds = [(ColumnKind::Int, false), (ColumnKind::Keyword, false), (ColumnKind::Float, false), (ColumnKind::Numeric { scale: 2 }, false), (ColumnKind::Int, true), (ColumnKind::Range(Box::new(ColumnKind::Int)), false)];
        let s = Schema::new(SchemaId { base: 7, paths: 0 }, vec![f], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect());
        let rows = oracle::random_rows(41, &s, 3_000);
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let whole = vec![build_rows(&s, &rows.iter().collect::<Vec<_>>())];
        // three segments clustered by column c: its lower keys, its upper keys, its NULLs
        let clustered = |c: usize| -> Vec<Part> {
            let mut sorted: Vec<&Row> = rows.iter().collect();
            sorted.sort_by(|a, b| match (&a.values[c], &b.values[c]) {
                (Value::Null, Value::Null) => Ordering::Equal,
                (Value::Null, _) => Ordering::Greater,
                (_, Value::Null) => Ordering::Less,
                (x, y) => pg_order(x, y),
            });
            let set = sorted.iter().filter(|r| r.values[c] != Value::Null).count();
            let cut = (set / 2..set).find(|&i| pg_order(&sorted[i - 1].values[c], &sorted[i].values[c]).is_ne()).unwrap_or(set / 2);
            [&sorted[..cut], &sorted[cut..set], &sorted[set..]].iter().map(|rs| build_rows(&s, rs)).collect()
        };
        let layouts: Vec<Vec<Part>> = (0..3).map(clustered).collect();
        let term = |t: &str| Pred::Leaf { field: 0, query: Query::Term(t.into()), weight: Weighting::Bm25 };
        let ops = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
        let (mut ran, mut pruned) = (0, 0);
        for seed in 0..200u64 {
            let c = (seed % 3) as u16; // the clustered column
            let pick = |i: u64| rows[(i.wrapping_mul(0x9E37_79B9) % rows.len() as u64) as usize].values[c as usize].clone();
            let key = Pred::Filter(match seed / 3 % 6 {
                0 => Filter::IsNull(c),
                1 | 2 => Filter::Cmp { col: c, op: ops[(seed / 18 % 6) as usize], value: pick(seed) },
                3 => Filter::In { col: c, values: (0..seed % 4).map(|i| pick(seed + i)).collect() },
                4 if c == 1 => Filter::Prefix { col: 1, prefix: match pick(seed) {
                    Value::Keyword(k) => k[..k.len().min(seed as usize % 3)].to_vec(),
                    _ => b"r".to_vec(),
                } },
                _ => Filter::Cmp { col: c, op: if seed % 2 == 0 { CmpOp::Ge } else { CmpOp::Lt }, value: pick(seed) },
            });
            let p = match seed / 18 % 4 {
                0 => Pred::And(vec![oracle::random_pred(seed, &s, &vocab), key]),
                1 => Pred::And(vec![key, Pred::Or(vec![term("t1"), term("t2")])]),
                2 => Pred::And(vec![term("t0"), key]),
                _ => Pred::And(vec![key, Pred::Not(Box::new(Pred::Filter(Filter::IsNull(3))))]),
            };
            let Ok(one) = Search::new(whole.clone(), p.clone()) else {
                assert!(Search::new(layouts[c as usize].clone(), p.clone()).is_err(), "{p:?}");
                continue;
            };
            let three = Search::new(layouts[c as usize].clone(), p.clone()).unwrap().with_counters();
            assert_eq!(bits(&three.top_k(30).unwrap()), bits(&one.top_k(30).unwrap()), "{p:?}");
            let n = one.count(&mut AllVisible).unwrap();
            assert_eq!(three.count(&mut AllVisible).unwrap(), n, "{p:?}");
            assert_eq!(n, oracle::search(&rows, &s, &p, &[]).len() as u64, "{p:?}");
            let by_key = vec![SortKey::Column { col: c, desc: seed % 2 == 0, nulls_first: seed % 4 < 2 }, SortKey::Score];
            let ordered = |x: &Search| bits(&x.clone().order(by_key.clone()).unwrap().top_k(20).unwrap());
            assert_eq!(ordered(&three), ordered(&one), "{p:?}");
            pruned += three.counters().segments_pruned;
            ran += 1;
        }
        assert!(ran >= 180, "{ran} of 200 predicates ran");
        assert!(pruned >= 500, "only {pruned} segments skipped: a weak test"); // 1,056 when written (60 before C4)
    }
    /// A host's reading of segment skipping (`Segment::filter_truth`, the planner's estimate in
    /// C6): FALSE exactly where a search prunes the segment, TRUE only where every row holds it.
    #[test]
    fn filter_truth_is_what_a_search_skips() {
        let s = seg3(&(0..100).map(|i| (Some(i as i64 + 1), Some(if i % 2 == 0 { b"b" as &[u8] } else { b"d" }), None)).collect::<Vec<_>>());
        let n = |op, v| Filter::Cmp { col: 0, op, value: Value::Int(v) };
        let filters = [
            n(CmpOp::Eq, 0),
            n(CmpOp::Eq, 50),
            n(CmpOp::Gt, 100),
            n(CmpOp::Ge, 1),
            n(CmpOp::Lt, 1),
            n(CmpOp::Le, 100),
            Filter::In { col: 0, values: vec![Value::Int(-1), Value::Int(500)] },
            Filter::In { col: 0, values: vec![Value::Int(7)] },
            Filter::IsNull(0),
            Filter::IsNull(2),
            Filter::Prefix { col: 1, prefix: b"c".to_vec() },
            Filter::Prefix { col: 1, prefix: b"e".to_vec() },
        ];
        for f in filters {
            let (matched, pruned) = kept(&s, f.clone());
            let t = s.filter_truth(&f);
            assert_eq!(t == Some(false), pruned, "{f:?}: {t:?}");
            if t == Some(true) {
                assert_eq!(matched, 100, "{f:?}");
            }
        }
        assert_eq!(s.filter_truth(&n(CmpOp::Ge, 1)), Some(true));
        assert_eq!(s.filter_truth(&n(CmpOp::Eq, 0)), Some(false));
        assert_eq!(s.filter_truth(&n(CmpOp::Eq, 50)), None);
        assert_eq!(s.filter_truth(&Filter::IsNull(2)), Some(true), "a column NULL in every row");
    }
}
