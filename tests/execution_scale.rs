//! Piece 5, execution and scale (`docs/superpowers/specs/2026-12-04-execution-scale-design.md`):
//! the engine's accessors for the host — scan counters, a cursor's buffered hits and sized first
//! refill, row locations and covered values — through the public API.

use bitbm25::oracle;
use bitbm25::{AllVisible, Agg, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Part, Pred, Query, ScanCounters, Schema, SchemaId, Search, Segment, TextValue, Value, Weighting};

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
