//! Piece 5, execution and scale (`docs/superpowers/specs/2026-12-04-execution-scale-design.md`):
//! the engine's accessors for the host — scan counters, a cursor's buffered hits and sized first
//! refill, row locations and covered values — through the public API.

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
