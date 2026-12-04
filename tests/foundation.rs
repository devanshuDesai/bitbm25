//! Contract v2 (`docs/superpowers/specs/2026-12-03-parity-foundation-design.md`): the conformance
//! suite for the parity foundation, through the public API alone.

use std::io;
use std::ops::RangeInclusive;
use std::sync::Arc;

use std::borrow::Cow;

use bitbm25::{oracle, Agg, AllVisible, Analyzer, BuildOptions, Builder, CollectionStats, Decimal, FieldSpec, FieldStats, Part, Pred, RangeFlags, RangeValue, Schema, SchemaId, Search, Segment, SharedThreshold, SortKey, SortTuple, SortValue, Truth, Value, Visibility, Weighting};

fn segment(docs: &[String]) -> Segment {
    let mut o = BuildOptions::default();
    (o.analyzer, o.positions) = (Analyzer::whitespace(), true);
    let mut b = Builder::new(o).unwrap();
    for (i, d) in docs.iter().enumerate() {
        b.add(i as u64, d).unwrap();
    }
    b.finish().unwrap()
}

mod stubs {
    use super::*;

    #[test]
    fn query_is_a_leaf() {
        let parts = vec![Part::new(segment(&oracle::corpus(3_000, 11, 40)), None)];
        let bits = |h: Vec<(u64, f32)>| h.into_iter().map(|(i, s)| (i, s.to_bits())).collect::<Vec<_>>();
        let mut hit = 0;
        for seed in 0..20 {
            let q = oracle::random_query(seed, 2);
            let Ok(a) = Search::new(parts.clone(), q.clone()) else { continue };
            hit += !a.top_k(1).unwrap().is_empty() as usize;
            let b = Search::new(parts.clone(), Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 }).unwrap();
            assert_eq!(bits(a.top_k(10).unwrap()), bits(b.top_k(10).unwrap()), "seed {seed}");
            assert_eq!(a.count(&mut AllVisible).unwrap(), b.count(&mut AllVisible).unwrap(), "seed {seed}");
        }
        assert!(hit >= 10, "only {hit} queries matched: a weak test");
    }

    struct Never;
    impl SharedThreshold for Never {
        fn get(&self) -> Option<SortTuple> {
            None
        }
    }

    #[test]
    fn unbuilt_is_unsupported() {
        let parts = vec![Part::new(segment(&oracle::corpus(100, 1, 10)), None)];
        let unsupported = |r: io::Result<()>| assert_eq!(r.unwrap_err().kind(), io::ErrorKind::Unsupported);
        let s = || Search::new(parts.clone(), bitbm25::Query::Term("t0".into())).unwrap();
        unsupported(s().order(vec![SortKey::Column { col: 0, desc: false, nulls_first: false }]).map(drop));
        unsupported(s().aggregate(&[Agg::Count(None)], &[], &mut AllVisible).map(drop));
        unsupported(s().bounded(10, Arc::new(Never)).next().unwrap().map(drop));
        assert!(s().order(vec![SortKey::Score]).is_ok());
        let mut c = s().cursor();
        assert!(c.next().is_some());
        assert_eq!(c.leaves(), [Truth::True]);
    }

    /// A host from before contract v2: only the three original methods.
    struct Odd;
    impl Visibility for Odd {
        fn all_visible(&mut self, _: RangeInclusive<u64>) -> bool {
            false
        }
        fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
            Ok(ids.iter().filter(|&&id| id % 2 == 1).count() as u64)
        }
    }

    #[test]
    fn default_visible() {
        let mut out = vec![true; 7];
        Odd.visible(&[1, 2, 3], &mut out).unwrap();
        assert_eq!(out, [true, false, true]);
        AllVisible.visible(&[4, 5], &mut out).unwrap();
        assert_eq!(out, [true, true]);
    }

    #[test]
    fn stats_bytes_round_trip() {
        let mut st = CollectionStats::default();
        st.fields.insert(0, FieldStats { rows: 10, total_len: 99, df: [("a".to_string(), 3)].into() });
        st.fields.insert(3, FieldStats { rows: 7, total_len: 12, df: [("b".to_string(), 1), ("ć".to_string(), 2)].into() });
        let b = st.to_bytes();
        assert_eq!(CollectionStats::from_bytes(&b).unwrap(), st);
        assert!(CollectionStats::from_bytes(&[b.as_slice(), &[0]].concat()).is_err());
        assert!(CollectionStats::from_bytes(&b[..b.len() - 1]).is_err());
    }

    #[test]
    fn sort_tuple_bytes() {
        let range = RangeValue { lower: Value::Int(3), upper: Value::Null, flags: RangeFlags { lower_inc: true, upper_inf: true, ..Default::default() } };
        let t = SortTuple {
            keys: vec![
                SortValue::Score(-0.0),
                SortValue::Value(Value::Null),
                SortValue::Value(Value::Float(f64::NAN)),
                SortValue::Value(Value::Numeric(Decimal::NegInf)),
                SortValue::Value(Value::Numeric(Decimal::Finite { digits: -12345, scale: -100 })),
                SortValue::Value(Value::Keyword(Cow::Borrowed(&[0xff, 0]))),
                SortValue::Value(Value::Range(Box::new(range))),
                SortValue::Value(Value::Multi(Cow::Owned(vec![Value::Date(i32::MIN), Value::Null, Value::Uuid([7; 16])]))),
            ],
            id: u64::MAX,
        };
        let b = t.to_bytes();
        let back = SortTuple::from_bytes(&b).unwrap();
        // NaN != NaN under PartialEq, so compare the bytes of the round trip
        assert_eq!(back.to_bytes(), b);
        assert_eq!(back.keys.len(), t.keys.len());
        for n in 0..b.len() {
            assert!(SortTuple::from_bytes(&b[..n]).is_err(), "{n} bytes");
        }
    }
}

mod oracle_ref {
    use super::*;
    use bitbm25::{oracle::Row, ColumnKind, ColumnSpec, Filter, Query, Sum};

    fn schema() -> Schema {
        let f = || FieldSpec::new(Analyzer::whitespace());
        Schema::new(SchemaId::default(), vec![f(), f()], vec![ColumnSpec::new(ColumnKind::Numeric { scale: 5 }, false)])
    }

    fn row(id: u64, title: Option<&str>, body: Option<&str>, n: Option<i128>) -> Row {
        let text = |t: Option<&str>| t.map(|t| vec![t.to_string()]);
        let n = n.map_or(Value::Null, |d| Value::Numeric(Decimal::Finite { digits: d, scale: 5 }));
        Row { id, texts: vec![text(title), text(body)], values: vec![n], excluded: false }
    }

    fn leaf(field: u16, t: &str) -> Pred {
        Pred::Leaf { field, query: Query::Term(t.into()), weight: Weighting::Bm25 }
    }

    fn near(got: &[(u64, f64)], want: &[(u64, f64)]) {
        assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.0, w.0, "{got:?} vs {want:?}");
            assert!((g.1 - w.1).abs() < 1e-12, "{got:?} vs {want:?}");
        }
    }

    #[test]
    fn hand_computed() {
        let s = schema();
        let rows = [row(1, Some("a b"), Some("c"), Some(1)), row(2, Some("a"), None, Some(2)), row(3, None, Some("c c d"), None)];
        // title: N 2, avglen 1.5, df(a) 2; body: N 2, avglen 2, df(c) 2; idf of both ln 1.2
        let idf = 1.2f64.ln();
        let a1 = idf * 2.2 / (1.0 + 1.2 * (0.25 + 0.75 * 2.0 / 1.5));
        let a2 = idf * 2.2 / (1.0 + 1.2 * (0.25 + 0.75 * 1.0 / 1.5));
        let c1 = idf * 2.2 / (1.0 + 1.2 * (0.25 + 0.75 * 1.0 / 2.0));
        let c3 = idf * 2.0 * 2.2 / (2.0 + 1.2 * (0.25 + 0.75 * 3.0 / 2.0));
        let or = Pred::Or(vec![leaf(0, "a"), leaf(1, "c")]);
        let mut want = vec![(1, a1 + c1), (2, a2), (3, c3)];
        want.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
        near(&oracle::search(&rows, &s, &or, &[]), &want);
        // NOT over a NULL body is UNKNOWN, so row 2 drops; row 1 (no d) passes and scores nothing
        near(&oracle::search(&rows, &s, &Pred::Not(Box::new(leaf(1, "d"))), &[SortKey::Score]), &[(1, 0.0)]);
        // dis-max: the better of the two leaves
        let dm = Pred::DisMax(vec![leaf(0, "a"), leaf(1, "c")]);
        let mut want = vec![(3, c3), (1, c1.max(a1)), (2, a2)];
        want.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
        near(&oracle::search(&rows, &s, &dm, &[]), &want);
        let c = Pred::Leaf { field: 0, query: Query::Term("a".into()), weight: Weighting::Constant(2.5) };
        near(&oracle::search(&rows, &s, &c, &[]), &[(1, 2.5), (2, 2.5)]);

        let all = oracle::aggregate(&rows, &s, &Pred::True, &[Agg::Sum(0), Agg::Count(None)], &[]);
        assert_eq!(all.groups.len(), 1);
        let g = &all.groups[0];
        assert_eq!((g.rows, g.states[0].count, g.states[1].count), (3, 2, 3));
        let Some(Sum::Exact(sum)) = &g.states[0].sum else { panic!("{:?}", g.states[0]) };
        assert_eq!((sum.negative, &sum.magnitude[..], sum.scale), (false, &[3u8][..], 5));
        // no rows: one group without a key, none with one
        let none = leaf(1, "zzz");
        let g = oracle::aggregate(&rows, &s, &none, &[Agg::Sum(0)], &[]);
        assert_eq!(g.groups.len(), 1);
        assert_eq!((g.groups[0].rows, g.groups[0].states[0].count, g.groups[0].states[0].sum.clone()), (0, 0, None));
        assert!(oracle::aggregate(&rows, &s, &none, &[Agg::Sum(0)], &[0]).groups.is_empty());
        // IS NULL is never UNKNOWN
        let isnull = Pred::Filter(Filter::IsNull(0));
        near(&oracle::search(&rows, &s, &isnull, &[]), &[(3, 0.0)]);
    }
}

/// A segment of `rows` under `s` (every row given, exclusions apart), and its part with the
/// rows marked excluded left out.
fn build_rows(s: &Schema, rows: &[bitbm25::oracle::Row]) -> Part {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let mut b = Builder::new(o).unwrap();
    for r in rows {
        let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
        let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
        b.add_row(r.id, &texts, &r.values[..s.columns.len().min(r.values.len())]).unwrap();
    }
    let seg = b.finish().unwrap();
    let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
    Part::new(seg, Some(ex))
}

mod fields {
    use super::*;
    use bitbm25::{oracle::Row, Merge, Query};

    fn schema(n: usize) -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId { base: 9, paths: 0 }, vec![f; n], vec![])
    }

    fn leaf(field: u16, q: Query) -> Pred {
        Pred::Leaf { field, query: q, weight: Weighting::Bm25 }
    }

    fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
        h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
    }

    /// For random queries on each field: the oracle's ranking and count, and pruned = exhaustive.
    fn check(parts: &[Part], s: &Schema, rows: &[Row], new: &dyn Fn(Pred) -> std::io::Result<Search>) {
        let mut matched = 0;
        for field in 0..s.fields.len() as u16 {
            for seed in 0..100 {
                let p = leaf(field, oracle::random_query(seed, 2));
                let Ok(search) = new(p.clone()) else { continue };
                let want = oracle::search(rows, s, &p, &[]);
                matched += !want.is_empty() as usize;
                let got = search.top_k(10).unwrap();
                oracle::check_ranking(&got, &want, 10).unwrap_or_else(|e| panic!("field {field} seed {seed}: {e}"));
                assert_eq!(bits(&got), bits(&oracle::top_k_exhaustive(&search, 10).unwrap()), "field {field} seed {seed}");
                assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "field {field} seed {seed}");
            }
        }
        assert!(matched > 50, "only {matched} queries matched");
        let _ = parts;
    }

    #[test]
    fn leaf_per_field() {
        let s = schema(2);
        let rows = oracle::random_rows(5, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        check(&parts, &s, &rows, &|p| Search::new(parts.clone(), p));
    }

    #[test]
    fn per_field_params() {
        let mut s = schema(2);
        s.fields[0].params = bitbm25::Params { k1: 2.0, b: 0.3 };
        let rows = oracle::random_rows(6, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        check(&parts, &s, &rows, &|p| Search::new(parts.clone(), p));
    }

    #[test]
    fn prefix_compatible_parts() {
        // the index's schema gained a field after the first part was built
        let mut old = schema(1);
        old.id = SchemaId { base: 9, paths: 0 };
        let mut new = schema(2);
        new.id = SchemaId { base: 9, paths: 1 };
        let mut rows = oracle::random_rows(7, &new, 2_000);
        rows[..800].iter_mut().for_each(|r| r.texts[1] = None); // built before field 1 existed
        let parts = vec![build_rows(&old, &rows[..800]), build_rows(&new, &rows[800..])];
        let sc = Arc::new(new.clone());
        check(&parts, &new, &rows, &|p| Search::in_schema(sc.clone(), parts.clone(), p));
        // a merge of the parts, under the schema, answers the same
        let merged = Merge::in_schema(sc.clone(), parts.clone()).unwrap();
        let mut bytes = Vec::new();
        merged.write_to(&mut bytes).unwrap();
        let seg = Segment::from_bytes(Arc::new(Aligned(bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect(), bytes.len()))).unwrap();
        assert_eq!(seg.info().fields, 2);
        assert_eq!(seg.info().schema, new.id);
        let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
        check(&[], &new, &live, &|p| Search::in_schema(sc.clone(), vec![Part::new(seg.clone(), None)], p));
        // parts the schema doesn't know are refused, and `new` wants one identity
        let mut newer = schema(2);
        newer.id = SchemaId { base: 9, paths: 2 };
        let ahead = build_rows(&newer, &rows[..10]);
        let q = || leaf(0, Query::Term("t1".into()));
        assert_eq!(Search::in_schema(sc.clone(), vec![ahead.clone()], q()).err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidInput));
        let mut other = schema(2);
        other.id = SchemaId { base: 10, paths: 0 };
        let foreign = build_rows(&other, &rows[..10]);
        assert!(Search::in_schema(sc.clone(), vec![foreign.clone()], q()).is_err());
        assert!(Merge::in_schema(sc.clone(), vec![ahead]).is_err());
        assert!(Search::new(parts.clone(), q()).is_err(), "two identities without a schema");
    }

    #[test]
    fn bound_scale_per_field() {
        let s = schema(2);
        let rows = oracle::random_rows(8, &s, 3_000);
        let parts = vec![build_rows(&s, &rows)];
        for field in 0..2u16 {
            for seed in 0..40 {
                let p = leaf(field, oracle::random_query(seed, 2));
                let Ok(search) = Search::new(parts.clone(), p) else { continue };
                let mut st = search.stats().unwrap();
                st.fields.get_mut(&field).unwrap().total_len *= 10; // the field's average length, tenfold
                let s2 = search.clone().with_stats(st);
                assert_eq!(bits(&s2.top_k(10).unwrap()), bits(&oracle::top_k_exhaustive(&s2, 10).unwrap()), "field {field} seed {seed}");
            }
        }
    }

    struct Aligned(Vec<u64>, usize);
    impl AsRef<[u8]> for Aligned {
        fn as_ref(&self) -> &[u8] {
            // SAFETY: the words hold at least .1 bytes
            unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
        }
    }
}

mod pred {
    use super::*;
    use bitbm25::{oracle::Row, ColumnKind, ColumnSpec, Filter, Query};
    use std::collections::BTreeSet;

    fn schema(fields: usize, kinds: &[(ColumnKind, bool)]) -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId::default(), vec![f; fields], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect())
    }

    fn ids(s: &Search) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        s.for_each(|id| {
            assert!(out.insert(id), "id {id} twice");
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        out
    }

    /// count and for_each against the oracle.
    fn agree(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred) -> bool {
        let search = Search::new(parts.to_vec(), p.clone()).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let want: BTreeSet<u64> = oracle::search(rows, s, p, &[]).into_iter().map(|h| h.0).collect();
        assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
        assert_eq!(ids(&search), want, "{p:?}");
        !want.is_empty()
    }

    #[test]
    fn not_leaf_null_vs_empty() {
        let s = schema(1, &[]);
        let row = |id, t: Option<&str>| Row { id, texts: vec![t.map(|t| vec![t.to_string()])], values: vec![], excluded: false };
        let rows = [row(1, None), row(2, Some("")), row(3, Some("x")), row(4, Some("y"))];
        let parts = vec![build_rows(&s, &rows)];
        let not_x = Pred::Not(Box::new(Pred::Leaf { field: 0, query: Query::Term("x".into()), weight: Weighting::Bm25 }));
        agree(&parts, &s, &rows, &not_x);
        let search = Search::new(parts, not_x).unwrap();
        assert_eq!(ids(&search), [2, 4].into());
    }

    fn only_cmp_and_isnull(p: &Pred) -> bool {
        match p {
            Pred::Filter(Filter::Cmp { .. } | Filter::IsNull(_)) | Pred::Leaf { .. } | Pred::True => true,
            Pred::Filter(_) => false,
            Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().all(only_cmp_and_isnull),
            Pred::Not(p) => only_cmp_and_isnull(p),
            _ => false,
        }
    }

    fn scalar_kinds() -> Vec<(ColumnKind, bool)> {
        [ColumnKind::Int, ColumnKind::Float, ColumnKind::Numeric { scale: 2 }, ColumnKind::Keyword, ColumnKind::Date, ColumnKind::Bool].into_iter().map(|k| (k, false)).collect()
    }

    #[test]
    fn random_counts() {
        let s = schema(2, &scalar_kinds());
        let rows = oracle::random_rows(31, &s, 4_000);
        let parts: Vec<Part> = rows.chunks(1_400).map(|c| build_rows(&s, c)).collect();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let (mut tried, mut matched) = (0, 0);
        for seed in 0..300 {
            let p = oracle::random_pred(seed, &s, &vocab);
            if !only_cmp_and_isnull(&p) {
                continue;
            }
            tried += 1;
            matched += agree(&parts, &s, &rows, &p) as usize;
        }
        assert!(tried > 100 && matched > 50, "{tried} tried, {matched} matched");
    }

    #[test]
    fn true_and_filter_only() {
        let s = schema(1, &scalar_kinds());
        let rows = oracle::random_rows(32, &s, 2_000);
        let parts: Vec<Part> = rows.chunks(700).map(|c| build_rows(&s, c)).collect();
        agree(&parts, &s, &rows, &Pred::True);
        assert_eq!(Search::new(parts.clone(), Pred::True).unwrap().count(&mut AllVisible).unwrap(), rows.iter().filter(|r| !r.excluded).count() as u64);
        for p in [
            Pred::Filter(Filter::IsNull(0)),
            Pred::Filter(Filter::Cmp { col: 0, op: bitbm25::CmpOp::Gt, value: Value::Int(1) }),
            Pred::Not(Box::new(Pred::Filter(Filter::Cmp { col: 1, op: bitbm25::CmpOp::Le, value: Value::Float(0.5) }))),
            Pred::And(vec![Pred::Filter(Filter::Cmp { col: 3, op: bitbm25::CmpOp::Ne, value: Value::Keyword(b"red".as_slice().into()) }), Pred::Not(Box::new(Pred::Filter(Filter::IsNull(4))))]),
        ] {
            assert!(agree(&parts, &s, &rows, &p), "{p:?} matched nothing");
        }
    }

    #[test]
    fn residual_true_fast_path() {
        let s = schema(1, &[]);
        let rows = oracle::random_rows(33, &s, 1_000);
        let parts = vec![build_rows(&s, &rows)];
        let leaf = Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: Weighting::Bm25 };
        for p in [Pred::And(vec![leaf.clone(), Pred::True]), Pred::Or(vec![leaf.clone()]), Pred::And(vec![Pred::True, Pred::Or(vec![leaf.clone()])])] {
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            assert_eq!(search.plan_kind(), "leaf", "{p:?}");
            let bare = Search::new(parts.clone(), leaf.clone()).unwrap();
            assert_eq!(search.top_k(20).unwrap(), bare.top_k(20).unwrap());
        }
        assert_eq!(Search::new(parts.clone(), Pred::Or(vec![leaf.clone(), Pred::True])).unwrap().plan_kind(), "tree");
    }
}

mod columns {
    use super::*;
    use bitbm25::{ColumnKind, ColumnSpec, Filter};

    #[test]
    fn impure_merges() {
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Int, false); 3]);
        let build = |impure: bool| {
            let mut o = BuildOptions::default();
            o.schema = Some(s.clone());
            let mut b = Builder::new(o).unwrap();
            b.add_row(1, &[Some(bitbm25::TextValue::One("a"))], &[Value::Int(1), Value::Null, Value::Int(3)]).unwrap();
            if impure {
                b.mark_impure(2);
            }
            b.finish().unwrap()
        };
        let (dirty, clean) = (build(true), build(false));
        assert_eq!(dirty.info().impure, [2]);
        assert!(clean.info().impure.is_empty());
        let mut bytes = Vec::new();
        bitbm25::Merge::new(vec![Part::new(dirty, None), Part::new(clean, None)]).unwrap().write_to(&mut bytes).unwrap();
        let words: Vec<u64> = bytes.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        struct W(Vec<u64>);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                // SAFETY: plain words
                unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.0.len() * 8) }
            }
        }
        assert_eq!(Segment::from_bytes(Arc::new(W(words))).unwrap().info().impure, [2]);
    }

    #[test]
    fn column_only_index() {
        let s = Schema::new(SchemaId::default(), vec![], [ColumnKind::Int, ColumnKind::Keyword, ColumnKind::Float].into_iter().map(|k| ColumnSpec::new(k, false)).collect());
        let rows = oracle::random_rows(34, &s, 1_500);
        let parts: Vec<Part> = rows.chunks(500).map(|c| build_rows(&s, c)).collect();
        assert_eq!(parts[0].segment.info().order_field, None);
        let vocab: Vec<String> = vec![];
        let mut matched = 0;
        for seed in 0..60 {
            let p = oracle::random_pred(seed, &s, &vocab);
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            let want = oracle::search(&rows, &s, &p, &[]);
            assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
            matched += !want.is_empty() as usize;
        }
        assert!(matched > 20);
        let _ = Filter::IsNull(0);
    }
}
