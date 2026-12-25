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
    build_rows_with(s, rows, |b| b)
}

fn build_rows_with(s: &Schema, rows: &[bitbm25::oracle::Row], set: impl FnOnce(Builder) -> Builder) -> Part {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let mut b = set(Builder::new(o).unwrap());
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
        seg.verify_deep().unwrap(); // every term encoded again: a merged two-field segment passes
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
        // and through the cursor (task 11)
        let streamed: BTreeSet<u64> = search.clone().cursor().map(|h| h.unwrap().0).collect();
        assert_eq!(streamed, [2, 4].into());
        // and through the aggregate (task 13)
        let out = search.aggregate(&[Agg::Count(None)], &[], &mut AllVisible).unwrap();
        assert_eq!(out.groups[0].rows, 2);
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

    fn all_kinds() -> Vec<(ColumnKind, bool)> {
        let mut k = scalar_kinds();
        k.extend([(ColumnKind::Range(Box::new(ColumnKind::Int)), false), (ColumnKind::Int, true), (ColumnKind::Keyword, true)]);
        k
    }

    #[test]
    fn random_counts() {
        let s = schema(2, &all_kinds());
        let rows = oracle::random_rows(31, &s, 4_000);
        let parts: Vec<Part> = rows.chunks(1_400).map(|c| build_rows(&s, c)).collect();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let (mut tried, mut matched) = (0, 0);
        for seed in 0..300 {
            let p = oracle::random_pred(seed, &s, &vocab);
            let _ = only_cmp_and_isnull; // Task 10 widened this to every filter kind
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
            // and the cursor and aggregate (tasks 11 and 13)
            let ids: Vec<u64> = search.clone().cursor().map(|h| h.unwrap().0).collect();
            assert_eq!(ids, want.iter().map(|h| h.0).collect::<Vec<_>>(), "{p:?}");
            let aggs = [Agg::Count(None), Agg::Sum(0), Agg::Max(2)];
            assert_eq!(format!("{:?}", search.aggregate(&aggs, &[1], &mut AllVisible).unwrap()), format!("{:?}", oracle::aggregate(&rows, &s, &p, &aggs, &[1])));
        }
        assert!(matched > 20);
        let _ = Filter::IsNull(0);
    }
}

mod filter {
    use super::*;
    use bitbm25::{oracle::Row, CmpOp, ColumnKind as K, ColumnSpec, Filter, RangeFlags, RangeOp, RangeValue};
    use std::borrow::Cow;

    fn schema(cols: Vec<ColumnSpec>) -> Schema {
        Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], cols)
    }

    fn row(id: u64, values: Vec<Value<'static>>) -> Row {
        Row { id, texts: vec![Some(vec!["w".into()])], values, excluded: false }
    }

    /// count and ids of `p` and of `NOT p` equal the oracle's.
    fn agree(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred) {
        for p in [p.clone(), Pred::Not(Box::new(p.clone()))] {
            let search = Search::new(parts.to_vec(), p.clone()).unwrap_or_else(|e| panic!("{p:?}: {e}"));
            let want: std::collections::BTreeSet<u64> = oracle::search(rows, s, &p, &[]).into_iter().map(|h| h.0).collect();
            let mut got = std::collections::BTreeSet::new();
            search.for_each(|id| {
                got.insert(id);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(got, want, "{p:?}");
            assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
        }
    }

    fn kw(b: &[u8]) -> Value<'static> {
        Value::Keyword(Cow::Owned(b.to_vec()))
    }

    #[test]
    fn edges() {
        let kinds = [K::Int, K::Float, K::Numeric { scale: 2 }, K::Bool, K::Uuid, K::Date, K::Timestamp, K::Keyword];
        let s = schema(kinds.iter().map(|k| ColumnSpec::new(k.clone(), false)).collect());
        let rows = oracle::random_rows(51, &s, 2_500);
        let parts: Vec<Part> = rows.chunks(900).map(|c| build_rows(&s, c)).collect();
        let ops = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
        for (col, _) in kinds.iter().enumerate() {
            // every value the column holds, and NULL
            let mut consts: Vec<Value<'static>> = rows.iter().map(|r| r.values[col].clone()).collect();
            consts.dedup();
            consts.truncate(12);
            consts.push(Value::Null);
            for c in &consts {
                for op in ops {
                    agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: col as u16, op, value: c.clone() }));
                }
            }
            agree(&parts, &s, &rows, &Pred::Filter(Filter::In { col: col as u16, values: vec![consts[0].clone(), consts[0].clone(), Value::Null] }));
            agree(&parts, &s, &rows, &Pred::Filter(Filter::In { col: col as u16, values: vec![] }));
            agree(&parts, &s, &rows, &Pred::Filter(Filter::IsNull(col as u16)));
        }
        let k = (kinds.len() - 1) as u16;
        for p in [&b""[..], b"a", b"\xff\xff", b"r"] {
            agree(&parts, &s, &rows, &Pred::Filter(Filter::Prefix { col: k, prefix: p.to_vec() }));
        }
    }

    #[test]
    fn ranges_and_arrays() {
        let s = schema(vec![ColumnSpec::new(K::Range(Box::new(K::Int)), false), ColumnSpec::new(K::Int, true), ColumnSpec::new(K::Keyword, true)]);
        let rows = oracle::random_rows(52, &s, 2_000);
        let parts: Vec<Part> = rows.chunks(700).map(|c| build_rows(&s, c)).collect();
        let r = |lo: Option<i64>, hi: Option<i64>, li, ui| {
            let flags = RangeFlags { lower_inc: li, upper_inc: ui, lower_inf: lo.is_none(), upper_inf: hi.is_none(), ..Default::default() };
            Value::Range(Box::new(RangeValue { lower: lo.map_or(Value::Null, Value::Int), upper: hi.map_or(Value::Null, Value::Int), flags }))
        };
        let empty = Value::Range(Box::new(RangeValue { lower: Value::Null, upper: Value::Null, flags: RangeFlags { empty: true, ..Default::default() } }));
        for v in [r(Some(-1), Some(2), true, false), r(None, Some(0), false, true), r(Some(7), None, true, false), empty.clone(), Value::Null] {
            for op in [RangeOp::Overlaps, RangeOp::Contains, RangeOp::ContainedBy] {
                agree(&parts, &s, &rows, &Pred::Filter(Filter::RangeOp { col: 0, op, value: v.clone() }));
            }
        }
        for x in [Value::Int(0), Value::Int(i64::MIN), Value::Int(100)] {
            agree(&parts, &s, &rows, &Pred::Filter(Filter::RangeOp { col: 0, op: RangeOp::Contains, value: x }));
        }
        for c in [Value::Int(1), Value::Int(i64::MAX), Value::Null] {
            for op in [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Ge] {
                agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: 1, op, value: c.clone() }));
            }
        }
        agree(&parts, &s, &rows, &Pred::Filter(Filter::In { col: 1, values: vec![Value::Null, Value::Int(1)] }));
        for arr in [vec![Value::Int(1), Value::Int(7)], vec![], vec![Value::Null]] {
            agree(&parts, &s, &rows, &Pred::Filter(Filter::RangeOp { col: 1, op: RangeOp::Overlaps, value: Value::Multi(Cow::Owned(arr)) }));
        }
        agree(&parts, &s, &rows, &Pred::Filter(Filter::RangeOp { col: 1, op: RangeOp::Overlaps, value: Value::Null }));
        agree(&parts, &s, &rows, &Pred::Filter(Filter::Prefix { col: 2, prefix: b"r".to_vec() }));
    }

    #[test]
    fn summary_exact() {
        // blocks of 64 rows built to hit each shortcut: all equal, all NULL, all NaN, NULLs among
        // failing values, and arrays [7], {} and [NULL]
        let s = schema(vec![ColumnSpec::new(K::Int, false), ColumnSpec::new(K::Float, false), ColumnSpec::new(K::Int, true)]);
        let mut rows = Vec::new();
        let mut id = 0;
        let mut push = |v: [Value<'static>; 3], rows: &mut Vec<Row>| {
            id += 1;
            rows.push(row(id, v.to_vec()));
        };
        let arr = |v: Vec<Value<'static>>| Value::Multi(Cow::Owned(v));
        for i in 0..64 * 6 {
            let blk = i / 64;
            let v = match blk {
                0 => [Value::Int(5), Value::Float(1.0), arr(vec![Value::Int(7)])],
                1 => [Value::Null, Value::Null, Value::Null],
                2 => [Value::Int(5), Value::Float(f64::NAN), arr(vec![])],
                3 => [if i % 2 == 0 { Value::Null } else { Value::Int(3) }, Value::Float(-0.0), arr(vec![Value::Null])],
                4 => [Value::Int(i as i64), Value::Float(0.0), if i % 3 == 0 { arr(vec![]) } else { arr(vec![Value::Int(7)]) }],
                _ => [Value::Int(9), Value::Float(f64::INFINITY), if i % 2 == 0 { arr(vec![Value::Null, Value::Int(7)]) } else { Value::Null }],
            };
            push(v, &mut rows);
        }
        // one segment in row order as added: rows must stay in their blocks
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        o.tuning = "order=added".into();
        let mut b = Builder::new(o).unwrap();
        for r in &rows {
            b.add_row(r.id, &[Some(bitbm25::TextValue::One("w"))], &r.values).unwrap();
        }
        let parts = vec![Part::new(b.finish().unwrap(), None)];
        for c in [Value::Int(5), Value::Int(3), Value::Int(4), Value::Int(9), Value::Int(1000), Value::Null] {
            for op in [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
                agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: 0, op, value: c.clone() }));
                let f = match &c {
                    Value::Int(x) => Value::Float(*x as f64),
                    _ => Value::Null,
                };
                agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: 1, op, value: f }));
                agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: 2, op, value: c.clone() }));
            }
            agree(&parts, &s, &rows, &Pred::Filter(Filter::In { col: 0, values: vec![c.clone()] }));
        }
        for c in [Value::Float(f64::NAN), Value::Float(0.0), Value::Float(-0.0)] {
            agree(&parts, &s, &rows, &Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Eq, value: c }));
        }
        for col in 0..3 {
            agree(&parts, &s, &rows, &Pred::Filter(Filter::IsNull(col)));
        }
    }

    #[test]
    fn missing_column_reads_null() {
        let old = Schema::new(SchemaId { base: 4, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Int, false)]);
        let new = Schema::new(SchemaId { base: 4, paths: 1 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Int, false), ColumnSpec::new(K::Keyword, false)]);
        let rows: Vec<Row> = (0..200).map(|i| row(i, vec![Value::Int(i as i64 % 7)])).collect();
        let parts = vec![build_rows(&old, &rows)];
        let sc = Arc::new(new.clone());
        let count = |p: Pred| Search::in_schema(sc.clone(), parts.clone(), p).unwrap().count(&mut AllVisible).unwrap();
        assert_eq!(count(Pred::Filter(Filter::IsNull(1))), 200);
        assert_eq!(count(Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Eq, value: kw(b"x") })), 0);
        assert_eq!(count(Pred::Not(Box::new(Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Eq, value: kw(b"x") })))), 0);
    }
}

mod scoring {
    use super::*;
    use bitbm25::{oracle::Row, CmpOp, ColumnKind as K, ColumnSpec, Filter, Query};

    fn schema() -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId::default(), vec![f; 2], [K::Int, K::Float, K::Keyword].into_iter().map(|k| ColumnSpec::new(k, false)).collect())
    }

    fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
        h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
    }

    fn leaf(field: u16, q: Query, weight: Weighting) -> Pred {
        Pred::Leaf { field, query: q, weight }
    }

    fn t(w: &str) -> Query {
        Query::Term(w.into())
    }

    fn c(x: f32) -> Pred {
        leaf(0, Query::All, Weighting::Constant(x))
    }

    /// Pruned top-k equals exhaustive bit for bit, and agrees with the oracle.
    fn check(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred, ks: &[usize]) -> bool {
        let search = Search::new(parts.to_vec(), p.clone()).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let want = oracle::search(rows, s, p, &[]);
        for &k in ks {
            let got = search.top_k(k).unwrap();
            assert_eq!(bits(&got), bits(&oracle::top_k_exhaustive(&search, k).unwrap()), "{p:?} k {k}");
            oracle::check_ranking(&got, &want, k).unwrap_or_else(|e| panic!("{p:?} k {k}: {e}"));
        }
        !want.is_empty()
    }

    #[test]
    fn random_pruned_equals_exhaustive() {
        let s = schema();
        let rows = oracle::random_rows(61, &s, 4_000);
        let parts: Vec<Part> = rows.chunks(1_500).map(|c| build_rows(&s, c)).collect();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let mut matched = 0;
        for seed in 0..400 {
            let p = oracle::random_pred(seed, &s, &vocab);
            matched += check(&parts, &s, &rows, &p, &[1, 10, 100]) as usize;
        }
        assert!(matched > 150, "{matched}");
    }

    fn small() -> (Schema, Vec<Row>, Vec<Part>) {
        let s = schema();
        let rows = oracle::random_rows(62, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        (s, rows, parts)
    }

    #[test]
    fn shared_term_two_leaves() {
        let (s, rows, parts) = small();
        let one = leaf(0, t("t1"), Weighting::Bm25);
        let two = Pred::Or(vec![one.clone(), one.clone()]);
        assert!(check(&parts, &s, &rows, &two, &[10]));
        let (a, b) = (Search::new(parts.clone(), one).unwrap().top_k(5).unwrap(), Search::new(parts.clone(), two).unwrap().top_k(5).unwrap());
        assert_eq!(a.iter().map(|h| h.0).collect::<Vec<_>>(), b.iter().map(|h| h.0).collect::<Vec<_>>());
        for (x, y) in a.iter().zip(&b) {
            assert!((y.1 - 2.0 * x.1).abs() <= 2.0 * x.1 * 1e-6);
        }
    }

    #[test]
    fn weight_overflow() {
        let (_, _, parts) = small();
        let refused = |p: Pred| assert_eq!(Search::new(parts.clone(), p.clone()).err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidInput), "{p:?}");
        refused(leaf(0, Query::Boost(Box::new(Query::Boost(Box::new(t("t1")), 1e30)), 1e30), Weighting::Bm25));
        refused(c(f32::INFINITY));
        refused(leaf(0, Query::Boost(Box::new(t("t1")), f32::NAN), Weighting::Bm25));
        refused(Pred::Or(vec![c(2e38), c(2e38)]));
        // a dis-max of two big constants is fine: the best of them
        let d = Search::new(parts.clone(), Pred::DisMax(vec![c(2e38), c(2e38)])).unwrap();
        assert_eq!(d.top_k(1).unwrap()[0].1, 2e38);
        // 1e37 on a row with tf 100 among short rows: no intermediate overflow
        let mut b = Builder::new(BuildOptions::default()).unwrap();
        b.add(0, &"x ".repeat(100)).unwrap();
        for i in 1..100 {
            b.add(i, "y").unwrap();
        }
        let seg = vec![Part::new(b.finish().unwrap(), None)];
        let hit = Search::new(seg, Pred::from(Query::Boost(Box::new(t("x")), 1e37))).unwrap().top_k(1).unwrap();
        assert!(hit[0].1.is_finite() && (hit[0].1 / 6.36e37 - 1.0).abs() < 0.01, "{hit:?}");
    }

    #[test]
    fn zero_threshold_many_blocks() {
        // the positive terms only in excluded rows and the first block; the filter admits the rest
        let s = schema();
        let mut rows: Vec<Row> = (0..5_000u64).map(|i| Row { id: i, texts: vec![Some(vec!["w".into()]), None], values: vec![Value::Int(i as i64 % 3), Value::Null, Value::Null], excluded: false }).collect();
        for r in rows.iter_mut().take(40) {
            r.texts[0] = Some(vec!["hit".into()]);
        }
        for r in rows.iter_mut().skip(3_000).take(20) {
            (r.texts[0], r.excluded) = (Some(vec!["hit".into()]), true);
        }
        let parts = vec![build_rows(&s, &rows)];
        let p = Pred::Or(vec![leaf(0, t("hit"), Weighting::Bm25), Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(1) })]);
        assert!(check(&parts, &s, &rows, &p, &[50, 2_000]));
        let got = Search::new(parts, p).unwrap().top_k(2_000).unwrap();
        let mut ids: Vec<u64> = got.iter().map(|h| h.0).collect();
        ids.dedup();
        assert_eq!(ids.len(), got.len(), "no row twice");
        assert!(got[40..].iter().all(|h| h.1 == 0.0) && got[40..].windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn non_positive_enumerates() {
        let (s, rows, parts) = small();
        for p in [
            leaf(0, Query::Boost(Box::new(t("t1")), -1.0), Weighting::Bm25),
            c(0.0),
            c(-2.0),
            Pred::Filter(Filter::IsNull(0)),
            Pred::True,
            Pred::Or(vec![leaf(0, Query::Boost(Box::new(t("t2")), -1.0), Weighting::Bm25), leaf(1, Query::Boost(Box::new(t("t3")), -0.5), Weighting::Bm25)]),
        ] {
            assert!(check(&parts, &s, &rows, &p, &[1, 7, 5_000]), "{p:?}");
        }
        // unequal negative scores: the higher (-1) first
        let p = leaf(0, Query::Boost(Box::new(t("t1")), -1.0), Weighting::Bm25);
        let hits = Search::new(parts.clone(), p).unwrap().top_k(100).unwrap();
        assert!(hits.windows(2).all(|w| w[0].1 > w[1].1 || (w[0].1 == w[1].1 && w[0].0 < w[1].0)));
    }

    #[test]
    fn or_filter_zero_rows() {
        let (s, rows, parts) = small();
        let p = Pred::Or(vec![leaf(0, t("t29"), Weighting::Bm25), Pred::Filter(Filter::IsNull(1))]);
        assert!(check(&parts, &s, &rows, &p, &[3, 50, 1_000]));
    }

    #[test]
    fn single_leaf_boost_fast_path() {
        let (_, _, parts) = small();
        let q = t("t1");
        let plain = Search::new(parts.clone(), q.clone()).unwrap();
        let boosted = Search::new(parts.clone(), Query::Boost(Box::new(q), 2.0)).unwrap();
        assert_eq!(boosted.plan_kind(), "leaf");
        let (a, b) = (plain.top_k(20).unwrap(), boosted.top_k(20).unwrap());
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.0, y.0);
            assert!((y.1 - 2.0 * x.1).abs() <= f32::EPSILON * 4.0 * y.1, "{x:?} {y:?}");
        }
        assert_eq!(Search::new(parts.clone(), Query::Boost(Box::new(t("t1")), -1.0)).unwrap().plan_kind(), "tree");
    }

    #[test]
    fn leaf_anywhere() {
        let (s, rows, parts) = small();
        let (a, b) = (leaf(0, t("t1"), Weighting::Bm25), leaf(1, t("t2"), Weighting::Bm25));
        let never = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(123_456) });
        for p in [
            Pred::Or(vec![Pred::Not(Box::new(a.clone())), b.clone()]),
            Pred::Or(vec![Pred::And(vec![a.clone(), never.clone()]), b.clone()]),
            Pred::DisMax(vec![Pred::And(vec![a.clone(), never]), b.clone()]),
            Pred::DisMax(vec![leaf(0, t("t1"), Weighting::Constant(-2.0)), leaf(1, t("t2"), Weighting::Constant(-3.0))]),
        ] {
            assert!(check(&parts, &s, &rows, &p, &[10, 500]), "{p:?}");
        }
    }

    #[test]
    fn single_accumulator() {
        let (_, _, parts) = small();
        let top = |p: Pred| Search::new(parts.clone(), p).unwrap().top_k(1).unwrap()[0].1;
        assert_eq!(top(Pred::Or(vec![c(1e30), Pred::Or(vec![c(-1e30), c(1.0)])])), 1.0);
        assert_eq!(top(Pred::And(vec![c(1e30), Pred::And(vec![c(-1e30), c(1.0)])])), 1.0);
        assert_eq!(top(Pred::Or(vec![c(1e30), Pred::DisMax(vec![Pred::Or(vec![c(-1e30), c(1.0)])])])), 0.0);
    }

    #[test]
    fn all_only_at_root() {
        let (s, rows, parts) = small();
        for q in [Query::Or(vec![t("t1"), Query::All]), Query::And(vec![Query::All, Query::Not(Box::new(t("t1")))])] {
            assert!(Search::new(parts.clone(), leaf(0, q, Weighting::Constant(1.0))).is_err());
        }
        for (q, w, score) in [(Query::All, Weighting::Constant(1.0), 1.0), (Query::Boost(Box::new(Query::All), 2.0), Weighting::Constant(1.0), 1.0), (Query::All, Weighting::Bm25, 0.0)] {
            let p = leaf(0, q, w);
            let hits = Search::new(parts.clone(), p.clone()).unwrap().top_k(10_000).unwrap();
            assert_eq!(hits.len(), rows.iter().filter(|r| !r.excluded && r.texts[0].is_some()).count());
            assert!(hits.iter().all(|h| h.1 == score));
            assert!(check(&parts, &s, &rows, &p, &[5]));
        }
    }

    #[test]
    fn leaf_truths() {
        let (s, rows, parts) = small();
        let (a, b) = (leaf(0, t("t1"), Weighting::Bm25), leaf(1, t("t2"), Weighting::Bm25));
        let p = Pred::Or(vec![a.clone(), Pred::Not(Box::new(b.clone())), Pred::Filter(Filter::IsNull(2))]);
        let mut cur = Search::new(parts, p.clone()).unwrap().cursor();
        let (mut n, mut seen) = (0, std::collections::HashSet::new());
        while let Some(hit) = cur.next() {
            let (id, _) = hit.unwrap();
            let r = rows.iter().find(|r| r.id == id).unwrap();
            let truth = |p: &Pred| {
                let one = [r.clone()];
                let sat = !oracle::search(&one, &s, p, &[]).is_empty();
                let not = !oracle::search(&one, &s, &Pred::Not(Box::new(p.clone())), &[]).is_empty();
                if sat { Truth::True } else if not { Truth::False } else { Truth::Unknown }
            };
            assert_eq!(cur.leaves(), [truth(&a), truth(&b)], "row {id}");
            assert!(seen.insert(id));
            n += 1;
        }
        assert_eq!(n, oracle::search(&rows, &s, &p, &[]).len());
    }
}

mod order {
    use super::*;
    use bitbm25::{oracle::Row, ColumnKind as K, ColumnSpec, Query, SortValue};
    use std::sync::Mutex;

    fn schema() -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId::default(), vec![f; 2], [K::Int, K::Float, K::Keyword, K::Date].into_iter().map(|k| ColumnSpec::new(k, false)).collect())
    }

    fn col(c: u16, desc: bool, nulls_first: bool) -> SortKey {
        SortKey::Column { col: c, desc, nulls_first }
    }

    /// The whole stream of `s`'s cursor.
    fn stream(s: Search) -> Vec<(u64, f32)> {
        s.cursor().map(|h| h.unwrap()).collect()
    }

    /// `got` is `want`'s order: ids exact, except rows whose every key before a score key is equal
    /// and whose oracle scores tie within check_ranking's tolerance may swap.
    fn same_order(rows: &[Row], keys: &[SortKey], got: &[(u64, f32)], want: &[(u64, f64)]) {
        assert_eq!(got.len(), want.len());
        let score_at = keys.iter().position(|k| *k == SortKey::Score);
        let row = |id: u64| rows.iter().find(|r| r.id == id).unwrap();
        let prefix = |id: u64| -> Vec<Vec<u8>> {
            keys[..score_at.unwrap_or(keys.len())].iter().filter_map(|k| if let SortKey::Column { col, .. } = k { let mut b = Vec::new(); bitbm25::oracle::encode_value(&row(id).values[*col as usize], &mut b); Some(b) } else { None }).collect()
        };
        let tol = |s: f64| 1e-5 * s.abs().max(1.0);
        let by_id: std::collections::HashMap<u64, f64> = want.iter().copied().collect();
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            if g.0 == w.0 {
                continue;
            }
            let (a, b) = (by_id[&g.0], w.1);
            assert!(score_at.is_some() && prefix(g.0) == prefix(w.0) && (a - b).abs() <= tol(b), "position {i}: got {g:?}, want {w:?} ({keys:?})");
        }
    }

    #[test]
    fn random_orders() {
        let s = schema();
        let rows = oracle::random_rows(71, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_100).map(|c| build_rows(&s, c)).collect();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let key_sets: Vec<Vec<SortKey>> = vec![
            vec![col(0, false, false)],
            vec![col(1, true, true), SortKey::Score],
            vec![SortKey::Score, col(2, false, true)],
            vec![col(3, true, false), col(0, false, true), SortKey::Score],
            vec![col(2, false, false), col(1, false, false)],
        ];
        for seed in 0..300 {
            let p = oracle::random_pred(seed, &s, &vocab);
            let keys = &key_sets[seed as usize % key_sets.len()];
            let search = Search::new(parts.clone(), p.clone()).unwrap().order(keys.clone()).unwrap();
            let want = oracle::search(&rows, &s, &p, keys);
            same_order(&rows, keys, &stream(search.clone()), &want);
            let k = 10.min(want.len());
            let top = search.top_k(10).unwrap();
            assert_eq!(top, oracle::top_k_exhaustive(&search, 10).unwrap(), "{p:?} {keys:?}");
            same_order(&rows, keys, &top, &want[..k]);
        }
    }

    #[test]
    fn exact_score_tie_column() {
        // equal texts: bit-identical scores; the column decides
        let s = schema();
        let rows: Vec<Row> = (0..300u64).map(|i| Row { id: i, texts: vec![Some(vec!["a b".into()]), None], values: vec![Value::Int((i * 7919 % 300) as i64), Value::Null, Value::Null, Value::Null], excluded: false }).collect();
        let parts = vec![build_rows(&s, &rows)];
        let keys = vec![SortKey::Score, col(0, true, false)];
        let p = Pred::Leaf { field: 0, query: Query::Term("a".into()), weight: Weighting::Bm25 };
        let got: Vec<u64> = stream(Search::new(parts, p.clone()).unwrap().order(keys.clone()).unwrap()).into_iter().map(|h| h.0).collect();
        let want: Vec<u64> = oracle::search(&rows, &s, &p, &keys).into_iter().map(|h| h.0).collect();
        assert_eq!(got, want);
    }

    /// A cursor's batches end with their last group of the first key whole, plus the row after it
    /// (one pass for a host that sorts groups, `LIMIT` above an Incremental Sort): every pull is
    /// still a prefix of the order, across parts, NULLs, either direction and later keys.
    #[test]
    fn grouped_batches_are_prefixes() {
        let s = schema();
        let rows: Vec<Row> = (0..3_000u64)
            .map(|i| {
                let text = if i % 3 == 0 { "a b" } else { "a" };
                let v = if i % 41 == 0 { Value::Null } else { Value::Int((i * 7 % 37) as i64) };
                Row { id: i * 2 + 1, texts: vec![Some(text.split(' ').map(String::from).collect()), None], values: vec![v, Value::Null, Value::Null, Value::Null], excluded: i % 97 == 0 }
            })
            .collect();
        let parts: Vec<Part> = rows.chunks(1_100).map(|c| build_rows(&s, c)).collect();
        let p = Pred::Leaf { field: 0, query: Query::Or(vec![Query::Term("a".into()), Query::Term("b".into())]), weight: Weighting::Bm25 };
        for keys in [vec![col(0, false, false)], vec![col(0, true, true)], vec![col(0, false, true), SortKey::Score], vec![SortKey::Score, col(0, false, false)]] {
            let search = Search::new(parts.clone(), p.clone()).unwrap().order(keys.clone()).unwrap();
            let want = oracle::search(&rows, &s, &p, &keys);
            for n in [1, 10, 11, 80, 91, 200, 1_000, usize::MAX] {
                let got: Vec<(u64, f32)> = search.clone().cursor().take(n).map(|h| h.unwrap()).collect();
                same_order(&rows, &keys, &got, &want[..n.min(want.len())]);
            }
        }
    }

    #[test]
    fn search_after_ties() {
        let s = schema();
        let rows: Vec<Row> = (0..1_000u64).map(|i| Row { id: i * 3 + 1, texts: vec![Some(vec!["a".into()]), None], values: vec![Value::Int(5), Value::Null, Value::Null, Value::Null], excluded: false }).collect();
        let parts: Vec<Part> = rows.chunks(300).map(|c| build_rows(&s, c)).collect();
        for keys in [vec![], vec![col(0, false, false)], vec![col(0, true, true), SortKey::Score]] {
            let got: Vec<u64> = stream(Search::new(parts.clone(), Pred::True).unwrap().order(keys.clone()).unwrap()).into_iter().map(|h| h.0).collect();
            assert_eq!(got, rows.iter().map(|r| r.id).collect::<Vec<_>>(), "{keys:?}");
        }
    }

    /// A threshold the test raises.
    struct Shared(Mutex<Option<SortTuple>>);
    impl SharedThreshold for Shared {
        fn get(&self) -> Option<SortTuple> {
            self.0.lock().unwrap().clone()
        }
    }

    #[test]
    fn bounded_threshold() {
        let s = schema();
        let rows = oracle::random_rows(72, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        for keys in [vec![], vec![col(0, false, true), SortKey::Score]] {
            let p = Pred::Or(vec![Pred::Leaf { field: 0, query: Query::Term("t1".into()), weight: Weighting::Bm25 }, Pred::Leaf { field: 1, query: Query::Term("t2".into()), weight: Weighting::Bm25 }]);
            let search = Search::new(parts.clone(), p).unwrap().order(keys.clone()).unwrap();
            let all = stream(search.clone());
            let shared = Arc::new(Shared(Mutex::new(None)));
            let mut cur = search.bounded(10, shared.clone());
            let mut got = Vec::new();
            let mut tenth = None;
            while let Some(h) = cur.next() {
                got.push(h.unwrap());
                if got.len() == 10 {
                    tenth = cur.tuple().cloned();
                    *shared.0.lock().unwrap() = tenth.clone();
                }
            }
            let tenth = tenth.expect("ten rows");
            // everything up to the 10th, and every row that ties with it, and nothing past it
            let until = all.iter().position(|h| h.0 == tenth.id).unwrap();
            assert_eq!(got, all[..=until], "{keys:?}");
            assert!(matches!(tenth.keys.last(), Some(SortValue::Score(_))) || !keys.is_empty());
        }
    }

    #[test]
    fn nulls_and_nan() {
        let s = schema();
        let v = |i: u64| match i % 5 {
            0 => Value::Null,
            1 => Value::Float(f64::NAN),
            2 => Value::Float(-0.0),
            3 => Value::Float(1.0),
            _ => Value::Float(f64::NEG_INFINITY),
        };
        let rows: Vec<Row> = (0..200u64).map(|i| Row { id: i, texts: vec![Some(vec!["w".into()]), None], values: vec![if i < 64 { if i % 2 == 0 { Value::Null } else { Value::Int(1) } } else { Value::Int(10) }, v(i), Value::Keyword(if i % 3 == 0 { b"\xff".to_vec() } else { b"a".to_vec() }.into()), Value::Null], excluded: false }).collect();
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        o.tuning = "order=added".into();
        let mut b = Builder::new(o).unwrap();
        for r in &rows {
            b.add_row(r.id, &[Some(bitbm25::TextValue::One("w"))], &r.values).unwrap();
        }
        let parts = vec![Part::new(b.finish().unwrap(), None)];
        for keys in [vec![col(1, false, false)], vec![col(1, true, true)], vec![col(2, false, true), col(1, false, false)], vec![col(0, false, false)], vec![col(0, true, true)]] {
            let search = Search::new(parts.clone(), Pred::True).unwrap().order(keys.clone()).unwrap();
            let want: Vec<u64> = oracle::search(&rows, &s, &Pred::True, &keys).into_iter().map(|h| h.0).collect();
            assert_eq!(stream(search.clone()).into_iter().map(|h| h.0).collect::<Vec<_>>(), want, "{keys:?}");
            // a block {NULL, 1} beside a block of 10s keeps its 1 under ascending NULLS LAST
            assert_eq!(search.top_k(5).unwrap().into_iter().map(|h| h.0).collect::<Vec<_>>(), want[..5]);
        }
        // refusals
        let base = || Search::new(parts.clone(), Pred::True).unwrap();
        assert!(base().order(vec![col(0, false, false), col(0, true, false)]).is_err());
        assert!(base().order(vec![col(9, false, false)]).is_err());
        assert!(base().order(vec![SortKey::Score, col(0, false, false), col(1, false, false), col(2, false, false)]).is_err());
    }
}

mod score_range {
    use super::*;
    use bitbm25::{FieldStats, Query};

    fn parts() -> Vec<Part> {
        let mut b = Builder::new(BuildOptions::default()).unwrap();
        for i in 0..2_000u64 {
            b.add(i, if i % 3 == 0 { "a b" } else { "b c" }).unwrap();
        }
        vec![Part::new(b.finish().unwrap(), None)]
    }

    fn boosted(w: &[f32]) -> Query {
        w.iter().fold(Query::Term("a".into()), |q, &w| Query::Boost(Box::new(q), w))
    }

    #[test]
    fn non_finite_weights_are_refused() {
        let p = parts();
        let refused = |q: Query| {
            let r = Search::new(p.clone(), q.clone()).and_then(|s| s.top_k(10));
            assert_eq!(r.err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidInput), "{q:?}");
        };
        refused(boosted(&[f32::NAN]));
        refused(boosted(&[f32::INFINITY]));
        refused(boosted(&[3e38, 3e38]));
        // a product that overflows f64 to infinity, then times zero: NaN
        let mut w = vec![0.0f32];
        w.extend([1e38f32; 10]); // multiplied from the outside in: infinity, then times the inner zero
        refused(boosted(&w));
        refused(Query::Or(vec![boosted(&w), Query::Term("b".into())]));
    }

    #[test]
    fn outside_statistics_are_checked() {
        let p = parts();
        let q = boosted(&[1e37]); // within range over 2,000 rows
        let s = Search::new(p.clone(), q).unwrap();
        assert!(s.top_k(1).is_ok());
        let mut st = s.stats().unwrap();
        // a collection of 1e19 rows: idf up to about 45, past f32 with this boost
        st.fields.get_mut(&0).unwrap().rows = 10_000_000_000_000_000_000;
        assert_eq!(s.clone().with_stats(st.clone()).top_k(1).err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidInput));
        // statistics that contradict themselves
        let plain = Search::new(p, Query::Term("a".into())).unwrap();
        let mut bad = plain.stats().unwrap();
        let f: &mut FieldStats = bad.fields.get_mut(&0).unwrap();
        f.df.insert("a".into(), f.rows + 1);
        assert_eq!(plain.clone().with_stats(bad).top_k(1).err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidInput));
        let mut empty = plain.stats().unwrap();
        let f = empty.fields.get_mut(&0).unwrap();
        (f.rows, f.total_len) = (0, 5);
        assert!(plain.with_stats(empty).top_k(1).is_err());
    }
}

mod limit_zero {
    use super::*;
    use bitbm25::{ColumnKind, ColumnSpec, Query};

    struct At(Option<SortTuple>);
    impl SharedThreshold for At {
        fn get(&self) -> Option<SortTuple> {
            self.0.clone()
        }
    }

    #[test]
    fn k_zero_is_empty() {
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Int, false)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        let mut b = Builder::new(o).unwrap();
        for i in 0..300u64 {
            b.add_row(i, &[Some(bitbm25::TextValue::One("a b"))], &[Value::Int(i as i64 % 7)]).unwrap();
        }
        let parts = vec![Part::new(b.finish().unwrap(), None)];
        let leaf = || Search::new(parts.clone(), Query::Term("a".into())).unwrap();
        let col = || leaf().order(vec![SortKey::Column { col: 0, desc: false, nulls_first: false }]).unwrap();
        let tree = || Search::new(parts.clone(), Pred::Or(vec![Query::Term("a".into()).into(), Pred::True])).unwrap();
        for s in [leaf(), col(), tree()] {
            assert!(s.top_k(0).unwrap().is_empty());
            assert_eq!(s.clone().bounded(0, Arc::new(At(None))).count(), 0);
            let some = SortTuple { keys: vec![SortValue::Score(1.0)], id: 3 };
            assert_eq!(s.clone().bounded(0, Arc::new(At(Some(some)))).count(), 0);
        }
    }
}

mod agg {
    use super::*;
    use bitbm25::{oracle::Row, AggOutput, ColumnKind as K, ColumnSpec, Decimal, Filter, Query, Sum};
    use std::collections::BTreeSet;

    fn schema() -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        Schema::new(SchemaId::default(), vec![f], [K::Int, K::Float, K::Numeric { scale: 2 }, K::Keyword, K::Date, K::Bool].into_iter().map(|k| ColumnSpec::new(k, false)).collect())
    }

    fn aggs_for(seed: u64) -> (Vec<Agg>, Vec<u16>) {
        let c = |i: u64| ((seed / 7 + i) % 6) as u16;
        let aggs = vec![Agg::Count(None), Agg::Count(Some(c(0))), Agg::Sum(c(1) % 3), Agg::Min(c(2)), Agg::Max(c(3)), Agg::Avg(c(4) % 3)];
        let group_by = if seed % 3 == 0 { vec![] } else { vec![[3u16, 5, 0, 4][(seed % 4) as usize]] };
        (aggs, group_by)
    }

    /// Equal outputs, comparing values by their bytes (NaN equal to NaN).
    fn same(a: &AggOutput, b: &AggOutput) -> bool {
        format!("{a:?}") == format!("{b:?}")
    }

    #[test]
    fn random() {
        let s = schema();
        let rows = oracle::random_rows(81, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_100).map(|c| build_rows(&s, c)).collect();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        for seed in 0..200 {
            let p = oracle::random_pred(seed, &s, &vocab);
            let (aggs, gb) = aggs_for(seed);
            let got = Search::new(parts.clone(), p.clone()).unwrap().aggregate(&aggs, &gb, &mut AllVisible).unwrap();
            let want = oracle::aggregate(&rows, &s, &p, &aggs, &gb);
            assert!(same(&got, &want), "{p:?} {aggs:?} {gb:?}\n got {got:?}\nwant {want:?}");
        }
    }

    fn one_col(kind: K, vals: Vec<Value<'static>>) -> (Schema, Vec<Row>, Vec<Part>) {
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(kind, false)]);
        let rows: Vec<Row> = vals.into_iter().enumerate().map(|(i, v)| Row { id: i as u64, texts: vec![Some(vec!["w".into()])], values: vec![v], excluded: false }).collect();
        let parts = vec![build_rows(&s, &rows)];
        (s, rows, parts)
    }

    #[test]
    fn edges() {
        let dec = |d: i128, s: i16| Value::Numeric(Decimal::Finite { digits: d, scale: s });
        let cases = [
            (K::Numeric { scale: -100 }, vec![dec(1, -100), dec(9, -100), dec(-3, -100)]),
            (K::Numeric { scale: 2 }, vec![dec(1, 2), Value::Numeric(Decimal::NaN), Value::Numeric(Decimal::PosInf), Value::Numeric(Decimal::NegInf)]),
            (K::Int, vec![Value::Int(i64::MIN), Value::Int(i64::MIN), Value::Null]),
            (K::Float, vec![Value::Float(1e308), Value::Float(1e308), Value::Float(-1e308)]),
            (K::Float, vec![Value::Float(1e16), Value::Float(1.0), Value::Float(-1e16)]),
            (K::Float, vec![Value::Float(-0.0), Value::Float(0.0), Value::Float(f64::NAN)]),
        ];
        for (kind, vals) in cases {
            let (s, rows, parts) = one_col(kind, vals);
            let aggs = [Agg::Sum(0), Agg::Min(0), Agg::Max(0), Agg::Avg(0), Agg::Count(Some(0))];
            for gb in [vec![], vec![0]] {
                let got = Search::new(parts.clone(), Pred::True).unwrap().aggregate(&aggs, &gb, &mut AllVisible).unwrap();
                assert!(same(&got, &oracle::aggregate(&rows, &s, &Pred::True, &aggs, &gb)), "{got:?}");
            }
        }
        let (_, _, parts) = one_col(K::Float, vec![Value::Float(1e16), Value::Float(1.0), Value::Float(-1e16)]);
        let out = Search::new(parts.clone(), Pred::True).unwrap().aggregate(&[Agg::Sum(0)], &[], &mut AllVisible).unwrap();
        assert_eq!(out.groups[0].states[0].sum, Some(Sum::Float(1.0)));
        // no rows: one group without a key, none with one
        let none = Pred::Filter(Filter::IsNull(0));
        let out = Search::new(parts.clone(), none.clone()).unwrap().aggregate(&[Agg::Sum(0)], &[], &mut AllVisible).unwrap();
        assert_eq!((out.groups.len(), out.groups[0].rows, out.groups[0].states[0].sum.clone()), (1, 0, None));
        assert!(Search::new(parts.clone(), none).unwrap().aggregate(&[Agg::Sum(0)], &[0], &mut AllVisible).unwrap().groups.is_empty());
        // several keys are piece 7's (tests/covering.rs): now answered
        let s = Search::new(parts, Pred::True).unwrap();
        assert_eq!(s.aggregate(&[Agg::Count(None)], &[0, 0], &mut AllVisible).unwrap().groups.len(), 3);
    }

    /// Visible rows: those whose id is in `yes`; ranges are approved every other time.
    struct Host {
        yes: BTreeSet<u64>,
        approved: Vec<(u64, u64)>,
        asked: Vec<u64>,
        flip: bool,
    }

    impl Visibility for Host {
        fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
            self.flip = !self.flip;
            let ok = self.flip && ids.clone().all(|i| self.yes.contains(&i) || !(0..100_000).contains(&i));
            if ok {
                self.approved.push((*ids.start(), *ids.end()));
            }
            ok
        }
        fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
            Ok(ids.iter().filter(|i| self.yes.contains(i)).count() as u64)
        }
        fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> std::io::Result<()> {
            assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids ascending");
            self.asked.extend_from_slice(ids);
            out.clear();
            out.extend(ids.iter().map(|i| self.yes.contains(i)));
            Ok(())
        }
    }

    #[test]
    fn visibility() {
        let s = schema();
        let rows = oracle::random_rows(82, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        let yes: BTreeSet<u64> = rows.iter().map(|r| r.id).filter(|id| id % 5 != 0).collect();
        let visible: Vec<Row> = rows.iter().filter(|r| yes.contains(&r.id)).cloned().collect();
        let p = Pred::Filter(Filter::Cmp { col: 0, op: bitbm25::CmpOp::Ge, value: Value::Int(0) });
        let aggs = [Agg::Count(None), Agg::Sum(2), Agg::Max(1)];
        let mut host = Host { yes, approved: vec![], asked: vec![], flip: false };
        let got = Search::new(parts, p.clone()).unwrap().aggregate(&aggs, &[3], &mut host).unwrap();
        assert!(same(&got, &oracle::aggregate(&visible, &s, &p, &aggs, &[3])));
        for id in &host.asked {
            assert!(!host.approved.iter().any(|&(lo, hi)| (lo..=hi).contains(id)), "{id} was in an approved range");
        }
    }

    /// A signed decimal at scale 2 as (negative, integer digits at that scale).
    fn at_scale2(t: &str) -> (bool, String) {
        let (neg, body) = t.strip_prefix('-').map_or((false, t), |b| (true, b));
        let (i, f) = body.split_once('.').unwrap_or((body, ""));
        let digits = format!("{i}{f:0<2}").trim_start_matches('0').to_string();
        (neg && !digits.is_empty(), digits)
    }

    /// `a + b` on (negative, digits) integers, in decimal text: independent of the engine's.
    fn text_add(a: (bool, String), b: (bool, String)) -> (bool, String) {
        fn cmp(x: &str, y: &str) -> std::cmp::Ordering {
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        }
        fn add(x: &str, y: &str) -> String {
            let (x, y): (Vec<u8>, Vec<u8>) = (x.bytes().rev().collect(), y.bytes().rev().collect());
            let (mut out, mut carry) = (Vec::new(), 0);
            for i in 0..x.len().max(y.len()) {
                let s = x.get(i).map_or(0, |c| c - b'0') + y.get(i).map_or(0, |c| c - b'0') + carry;
                out.push(b'0' + s % 10);
                carry = s / 10;
            }
            if carry > 0 {
                out.push(b'0' + carry);
            }
            String::from_utf8(out.into_iter().rev().collect()).unwrap().trim_start_matches('0').to_string()
        }
        fn sub(x: &str, y: &str) -> String {
            // x ≥ y
            let (x, y): (Vec<u8>, Vec<u8>) = (x.bytes().rev().collect(), y.bytes().rev().collect());
            let (mut out, mut borrow) = (Vec::new(), 0i8);
            for i in 0..x.len() {
                let mut d = (x[i] - b'0') as i8 - y.get(i).map_or(0, |c| (c - b'0') as i8) - borrow;
                borrow = (d < 0) as i8;
                if d < 0 {
                    d += 10;
                }
                out.push(b'0' + d as u8);
            }
            String::from_utf8(out.into_iter().rev().collect()).unwrap().trim_start_matches('0').to_string()
        }
        let r = match (a.0 == b.0, cmp(&a.1, &b.1)) {
            (true, _) => (a.0, add(&a.1, &b.1)),
            (false, std::cmp::Ordering::Less) => (b.0, sub(&b.1, &a.1)),
            (false, _) => (a.0, sub(&a.1, &b.1)),
        };
        (r.0 && !r.1.is_empty(), r.1)
    }

    /// A `BigSum`'s magnitude bytes (big-endian) in decimal text.
    fn decimal(mag: &[u8]) -> String {
        let (mut n, mut out) = (mag.to_vec(), Vec::new());
        while n.iter().any(|&b| b != 0) {
            let mut rem = 0u32;
            for b in n.iter_mut() {
                let cur = rem * 256 + *b as u32;
                *b = (cur / 10) as u8;
                rem = cur % 10;
            }
            out.push(b'0' + rem as u8);
        }
        String::from_utf8(out.into_iter().rev().collect()).unwrap()
    }

    /// Wide numerics (more digits than an i128 holds) mixed with narrow ones: sums equal a
    /// decimal-text sum written here (independent of the engine's big integers) whatever the
    /// signs and sizes; min, max and count over a scale-2 column don't fold; grouping by the
    /// column agrees with the oracle; a sum built with defaults refuses to subtract.
    #[test]
    fn wide_numerics() {
        let s = schema();
        let texts: Vec<String> = (0..400usize)
            .map(|i| match i % 5 {
                0 => format!("{}{}.{:02}", i % 9 + 1, "7".repeat(40 + i % 13), i % 100),
                1 => format!("-{}{}.{:02}", i % 7 + 1, "3".repeat(45), i * 7 % 100),
                2 => format!("{i}.{:02}", i % 100),
                3 => format!("-{i}.5"),
                _ => format!("1{}", "0".repeat(100 + i % 50)),
            })
            .collect();
        let rows: Vec<Row> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut values = vec![Value::Null; 6];
                values[2] = Value::numeric_from_text(t, Some(2)).unwrap();
                values[3] = Value::Keyword(Cow::Owned(vec![b'a' + (i % 3) as u8]));
                Row { id: i as u64, texts: vec![Some(vec!["a".into()])], values, excluded: false }
            })
            .collect();
        assert!(rows.iter().any(|r| matches!(r.values[2], Value::WideNumeric(_))));
        let parts: Vec<Part> = rows.chunks(150).map(|c| build_rows(&s, c)).collect();
        let search = Search::new(parts.clone(), Pred::True).unwrap();
        let aggs = [Agg::Sum(2), Agg::Count(Some(2)), Agg::Min(2), Agg::Max(2)];
        let got = search.aggregate(&aggs, &[3], &mut AllVisible).unwrap();
        assert!(same(&got, &oracle::aggregate(&rows, &s, &Pred::True, &aggs, &[3])));
        for g in &got.groups {
            let want = rows.iter().filter(|r| r.values[3] == g.key[0]).fold((false, String::new()), |acc, r| text_add(acc, at_scale2(&texts[r.id as usize])));
            match &g.states[0].sum {
                Some(Sum::Exact(b)) => {
                    assert_eq!((b.negative, decimal(&b.magnitude), b.scale), (want.0, want.1.clone(), 2), "group {:?}", g.key);
                    assert!(b.fixed_scale);
                }
                other => panic!("{other:?}"),
            }
        }
        // grouped by the numeric column itself: wide keys
        let by = search.aggregate(&[Agg::Count(None)], &[2], &mut AllVisible).unwrap();
        assert!(same(&by, &oracle::aggregate(&rows, &s, &Pred::True, &[Agg::Count(None)], &[2])));
        // a sum not marked as at its column's scale doesn't subtract
        let mut a = search.aggregate(&[Agg::Sum(2)], &[], &mut AllVisible).unwrap();
        let mut b = a.clone();
        if let Some(Sum::Exact(x)) = &mut b.groups[0].states[0].sum {
            x.fixed_scale = false;
        }
        assert!(a.subtract(&b).is_err());
    }

    #[test]
    fn subtract() {
        let s = schema();
        let rows = oracle::random_rows(83, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        let all = Pred::True;
        let some = Pred::Filter(Filter::Cmp { col: 0, op: bitbm25::CmpOp::Lt, value: Value::Int(2) });
        let rest = Pred::Not(Box::new(some.clone()));
        let aggs = [Agg::Count(None), Agg::Sum(0), Agg::Sum(2), Agg::Count(Some(4))];
        for gb in [vec![], vec![5u16]] {
            let mut whole = Search::new(parts.clone(), all.clone()).unwrap().aggregate(&aggs, &gb, &mut AllVisible).unwrap();
            let part = Search::new(parts.clone(), some.clone()).unwrap().aggregate(&aggs, &gb, &mut AllVisible).unwrap();
            whole.subtract(&part).unwrap();
            // rows of `rest` plus rows where the filter is UNKNOWN (NULL col 0), which both sides lack
            let unknown = Pred::Filter(Filter::IsNull(0));
            let want = oracle::aggregate(&rows, &s, &Pred::Or(vec![rest.clone(), unknown]), &aggs, &gb);
            assert!(same(&whole, &want), "{gb:?}\n got {whole:?}\nwant {want:?}");
        }
        // min doesn't subtract
        let mut a = Search::new(parts.clone(), all).unwrap().aggregate(&[Agg::Min(0)], &[], &mut AllVisible).unwrap();
        let b = Search::new(parts, some).unwrap().aggregate(&[Agg::Min(0)], &[], &mut AllVisible).unwrap();
        assert!(a.subtract(&b).is_err());
        let _ = Query::All;
    }
}

mod errors {
    use super::*;
    use bitbm25::{diagnostic, ColumnKind, ColumnSpec, Diagnostic, Filter, Merge, Query};

    /// Codex r3 #9: TINQL syntax errors point at the token (or the text's end); refusals of later
    /// pieces' constructs, corrupt bytes and bad analyzer configs carry ids too.
    #[test]
    fn syntax_spans_and_ids() {
        let refusal = |a: &Analyzer, text: &str| match diagnostic(&Query::parse_tin(a, text).unwrap_err()) {
            Some(Diagnostic::Refused { id, span, .. }) => (*id, span.clone()),
            _ => panic!("no diagnostic for {text:?}"),
        };
        let ws = Analyzer::whitespace();
                assert_eq!(refusal(&ws, "NOT a"), ("tinql-syntax-error", Some(0..3)));
        assert_eq!(refusal(&ws, "a )"), ("tinql-syntax-error", Some(2..3)));
        assert_eq!(refusal(&ws, "(a"), ("tinql-syntax-error", Some(2..2)));
        assert_eq!(refusal(&Analyzer::default(), "a wi^10001"), ("tinql-boost-out-of-range", Some(4..10)));
        let seg = { let mut b = Builder::new(BuildOptions::default()).unwrap(); b.add(1, "a").unwrap(); b.finish().unwrap() };
        let e = Search::new(vec![Part::new(seg.clone(), None)], Query::Term("a".into())).unwrap().aggregate(&[Agg::Count(None)], &[0, 1], &mut AllVisible).unwrap_err();
        assert_eq!((e.kind(), id_of(&e)), (std::io::ErrorKind::InvalidInput, "invalid-input")); // no column 0 (several keys: piece 7)
        assert_eq!(id_of(&"standard stem=english case=preserve".parse::<Analyzer>().unwrap_err()), "analyzer-config-invalid");
        let mut bytes = Vec::new();
        Merge::new(vec![Part::new(seg, None)]).unwrap().write_to(&mut bytes).unwrap();
        bytes[0] ^= 1; // not a segment
        let words: Vec<u64> = bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
        struct W(Vec<u64>);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                // SAFETY: plain words
                unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.0.len() * 8) }
            }
        }
        assert_eq!(id_of(&Segment::from_bytes(Arc::new(W(words))).err().unwrap()), "index-corrupt");
    }

    fn id_of(e: &std::io::Error) -> &'static str {
        match diagnostic(e).unwrap_or_else(|| panic!("no diagnostic on {e}")) {
            Diagnostic::Refused { id, .. } => id,
            Diagnostic::Incompatible(_) => "incompatible",
            _ => "other",
        }
    }

    #[test]
    fn every_refusal_has_an_id() {
        let s = Schema::new(SchemaId { base: 1, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::Int, true)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for i in 0..50u64 {
            b.add_row(i, &[Some(bitbm25::TextValue::One("a b"))], &[Value::Int(i as i64), Value::Null]).unwrap();
        }
        let seg = b.finish().unwrap();
        let parts = vec![Part::new(seg.clone(), None)];
        let new = |p: Pred| Search::new(parts.clone(), p).err().expect("refused");
        let a = || Query::Term("a".into());
        let cases: Vec<(&str, std::io::Error)> = vec![
            ("tinql-boost-out-of-range", Query::parse_tin(&Analyzer::whitespace(), "a^10001").unwrap_err()),
            ("query-too-many-patterns", new(Query::Or((0..70).map(|i| Query::Prefix(format!("p{i}"))).collect()).into())),
            ("query-too-deep", new((0..200).fold(a(), |q, _| Query::And(vec![q])).into())),
            ("filter-type-mismatch", new(Pred::Filter(Filter::Cmp { col: 0, op: bitbm25::CmpOp::Eq, value: Value::Float(1.0) }))),
            ("order-too-many-keys", Search::new(parts.clone(), a()).unwrap().order(vec![SortKey::Score; 4]).err().unwrap()),
            ("order-unsupported-column", Search::new(parts.clone(), a()).unwrap().order(vec![SortKey::Column { col: 1, desc: false, nulls_first: false }]).err().unwrap()),
            ("schema-mismatch", Search::in_schema(Arc::new(Schema::new(SchemaId { base: 2, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![])), parts.clone(), a()).err().unwrap()),
            ("stats-missing-term", Search::new(parts.clone(), a()).unwrap().with_stats(Default::default()).top_k(1).err().unwrap()),
            ("phrase-needs-positions", new(Query::Phrase(vec!["a".into(), "b".into()]).into())),
            ("value-out-of-range", Builder::new({ let mut o = BuildOptions::default(); o.schema = Some(s.clone()); o }).unwrap().add_row(1, &[None], &[Value::Float(1.0)]).unwrap_err()),
            ("weight-out-of-range", new(Pred::Or(vec![Pred::Leaf { field: 0, query: Query::All, weight: Weighting::Constant(3e38) }; 2]))),
        ];
        for (want, e) in &cases {
            assert_eq!(id_of(e), *want, "{e}");
        }
        // exclusions of another segment, k1/b that differ
        let other = { let mut b = Builder::new(BuildOptions::default()).unwrap(); b.add(1, "a").unwrap(); b.finish().unwrap() };
        let foreign = Part::new(seg.clone(), Some(other.exclude(None, |_| false).unwrap()));
        assert_eq!(id_of(&Search::new(vec![foreign.clone()], a()).err().unwrap()), "exclusion-foreign");
        assert_eq!(id_of(&Merge::new(vec![foreign]).err().unwrap()), "exclusion-foreign");
        let k1 = { let mut o = BuildOptions::default(); o.params = bitbm25::Params { k1: 2.0, b: 0.5 }; let mut b = Builder::new(o).unwrap(); b.add(2, "a").unwrap(); b.finish().unwrap() };
        assert_eq!(id_of(&Search::new(vec![Part::new(other, None), Part::new(k1, None)], a()).err().unwrap()), "params-mismatch");
        // a query error names where it is
        let e = Query::parse_tin(&Analyzer::whitespace(), "red AND blu^10001 fish").unwrap_err();
        let Some(Diagnostic::Refused { span: Some(span), .. }) = diagnostic(&e) else { panic!("no span: {e}") };
        assert_eq!(&"red AND blu^10001 fish"[span.clone()], "^10001");
        // format versions: Incompatible inside the diagnostic
        let mut bytes = Vec::new();
        seg.clone().info();
        Builder::new(BuildOptions::default()).unwrap().write_to(&mut bytes).unwrap();
        bytes[8] = 6;
        let words: Vec<u64> = bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
        struct W(Vec<u64>, usize);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                // SAFETY: plain words, at least .1 bytes
                unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
            }
        }
        let e = Segment::from_bytes(Arc::new(W(words, bytes.len()))).err().unwrap();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Incompatible(i)) if i.found == 6));
    }
}

mod fused {
    use super::*;
    use bitbm25::{CmpOp, ColumnKind as K, ColumnSpec, Filter, Query};

    fn setup() -> (Schema, Vec<bitbm25::oracle::Row>, Vec<Part>) {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        let s = Schema::new(SchemaId::default(), vec![f; 2], [K::Int, K::Keyword].into_iter().map(|k| ColumnSpec::new(k, false)).collect());
        let rows = oracle::random_rows(91, &s, 4_000);
        let parts: Vec<Part> = rows.chunks(1_500).map(|c| build_rows(&s, c)).collect();
        (s, rows, parts)
    }

    fn leaf(field: u16, q: Query) -> Pred {
        Pred::Leaf { field, query: q, weight: Weighting::Bm25 }
    }

    fn t(w: &str) -> Query {
        Query::Term(w.into())
    }

    /// The fused search agrees with the oracle: top-k, pruned = exhaustive, count, the cursor and
    /// its leaf results.
    fn agree(s: &Schema, rows: &[bitbm25::oracle::Row], parts: &[Part], p: &Pred, kind: &str, leaves: usize) {
        let search = Search::new(parts.to_vec(), p.clone()).unwrap();
        assert_eq!(search.plan_kind(), kind, "{p:?}");
        let want = oracle::search(rows, s, p, &[]);
        for k in [1, 10, 1_000] {
            let got = search.top_k(k).unwrap();
            assert_eq!(got, oracle::top_k_exhaustive(&search, k).unwrap(), "{p:?}");
            oracle::check_ranking(&got, &want, k).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        }
        assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64);
        let mut cur = search.cursor();
        let mut n = 0;
        while let Some(h) = cur.next() {
            h.unwrap();
            assert_eq!(cur.leaves().len(), leaves);
            n += 1;
        }
        assert_eq!(n, want.len());
    }

    #[test]
    fn leaf_and_filters() {
        let (s, rows, parts) = setup();
        let f = |op, v: i64| Pred::Filter(Filter::Cmp { col: 0, op, value: Value::Int(v) });
        for p in [
            Pred::And(vec![leaf(0, Query::Or(vec![t("t1"), t("t2")])), f(CmpOp::Lt, 2)]),
            Pred::And(vec![f(CmpOp::Ge, 0), leaf(1, t("t3")), Pred::Filter(Filter::IsNull(1))]),
            Pred::And(vec![leaf(0, Query::And(vec![t("t1"), t("t4")])), f(CmpOp::Eq, 7), Pred::True]),
        ] {
            agree(&s, &rows, &parts, &p, "leaf", 1);
        }
    }

    /// A column with no NULL row: filters its whole range settles (TRUE or FALSE in every row),
    /// and ones it does not, over rows whose values are out of order.
    #[test]
    fn whole_column_filters() {
        let (s, mut rows, _) = setup();
        for r in rows.iter_mut() {
            r.values[0] = Value::Int((r.id * 7919 % 1000) as i64);
        }
        let parts: Vec<Part> = rows.chunks(1_500).map(|c| build_rows(&s, c)).collect();
        let f = |op, v: i64| Pred::Filter(Filter::Cmp { col: 0, op, value: Value::Int(v) });
        for (op, v) in [(CmpOp::Lt, 1000), (CmpOp::Ge, 0), (CmpOp::Lt, 0), (CmpOp::Gt, 999), (CmpOp::Lt, 100), (CmpOp::Ne, 5)] {
            agree(&s, &rows, &parts, &Pred::And(vec![leaf(0, Query::Or(vec![t("t1"), t("t2")])), f(op, v)]), "leaf", 1);
            agree(&s, &rows, &parts, &Pred::And(vec![leaf(0, Query::And(vec![t("t1"), t("t2")])), f(op, v)]), "leaf", 1);
        }
    }

    /// An OR of leaves that match where they hold a term, over two fields: counted and visited as
    /// the union of their terms' rows.
    #[test]
    fn or_of_term_leaves() {
        let (s, rows, parts) = setup();
        let c = |field, q| Pred::Leaf { field, query: q, weight: Weighting::Constant(1.5) };
        for (p, leaves) in [
            (Pred::Or(vec![leaf(0, Query::Or(vec![t("t1"), t("t2")])), leaf(1, Query::Or(vec![t("t1"), t("t3")]))]), 2),
            (Pred::Or(vec![leaf(0, t("t4")), Pred::Or(vec![c(1, t("t4")), leaf(1, Query::Boost(Box::new(t("t5")), 2.0))])]), 3),
        ] {
            agree(&s, &rows, &parts, &p, "tree", leaves);
        }
    }

    /// Review C1: rows holding no term score a constant; once the heap is full they must still
    /// be read, to win ties by id. The later part holds the lower ids.
    #[test]
    fn constant_rows_tie_across_parts() {
        let (s, mut rows, _) = setup();
        rows.truncate(400);
        for (i, r) in rows.iter_mut().enumerate() {
            r.id = if i < 200 { 1_000 + i as u64 } else { i as u64 - 200 };
            r.texts[0] = Some(vec!["w".into()]);
            r.excluded = false;
        }
        let parts: Vec<Part> = rows.chunks(200).map(|c| build_rows(&s, c)).collect();
        let all = Pred::Leaf { field: 0, query: Query::All, weight: Weighting::Constant(1.0) };
        for p in [all.clone(), Pred::Or(vec![all, leaf(1, t("t1"))])] {
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            let want = oracle::search(&rows, &s, &p, &[]);
            for k in [1, 5, 50] {
                let got = search.top_k(k).unwrap();
                assert_eq!(got, oracle::top_k_exhaustive(&search, k).unwrap(), "{p:?} k={k}");
                oracle::check_ranking(&got, &want, k).unwrap_or_else(|e| panic!("{p:?}: {e}"));
            }
        }
    }

    /// Review I1, I2: empty ANDs and ORs fold to what they mean, not to a panic or to rows.
    #[test]
    fn empty_folds() {
        let (s, rows, parts) = setup();
        for p in [Pred::Or(vec![]), Pred::Or(vec![Pred::Or(vec![])]), Pred::And(vec![leaf(0, t("t1")), leaf(0, Query::And(vec![]))]), Pred::Or(vec![leaf(0, t("t1")), leaf(0, Query::Or(vec![Query::And(vec![])]))])] {
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            assert_eq!(search.count(&mut AllVisible).unwrap(), oracle::search(&rows, &s, &p, &[]).len() as u64, "{p:?}");
        }
    }

    /// Review M1: an AND fold of more than 64 leaves still numbers every leaf.
    #[test]
    fn wide_and_fold_numbers_every_leaf() {
        let (s, _, _) = setup();
        let words: Vec<String> = (0..70).map(|i| format!("w{i}")).collect();
        let row = bitbm25::oracle::Row { id: 7, texts: vec![Some(words.clone()), None], values: vec![Value::Null, Value::Null], excluded: false };
        let part = build_rows(&s, std::slice::from_ref(&row));
        let p = Pred::And(words.iter().map(|w| leaf(0, t(w))).collect());
        let search = Search::new(vec![part], p).unwrap();
        let mut cur = search.cursor();
        assert!(cur.next().is_some());
        assert_eq!(cur.leaves().len(), 70);
    }

    /// Review M2: a fold that would nest one level too deep runs unfolded, not refused.
    #[test]
    fn fold_never_deepens_past_the_limit() {
        let (s, rows, parts) = setup();
        // an OR-rooted query 64 deep: Or[t1, And[t2, Or[t1, And[t2, ...]]]]
        let mut q = t("t1");
        for d in 0..62 {
            q = if d % 2 == 0 { Query::And(vec![t("t2"), q]) } else { Query::Or(vec![t("t1"), q]) };
        }
        let deep = Query::Or(vec![t("t3"), q]);
        let p = Pred::And(vec![leaf(0, deep.clone()), leaf(0, t("t9"))]);
        Search::new(parts.clone(), Pred::Leaf { field: 0, query: deep, weight: Weighting::Bm25 }).expect("the leaf alone is accepted");
        let search = Search::new(parts, p.clone()).expect("so is the AND of it");
        assert_eq!(search.count(&mut AllVisible).unwrap(), oracle::search(&rows, &s, &p, &[]).len() as u64);
    }

    /// Follow-up 3: verify_deep's walk (every term read with checked reads and encoded again) passes
    /// segments with two fields, positions, preserved gaps (extents past lengths), NULL fields and
    /// columns, built and merged, written and reopened.
    #[test]
    fn written_segments_verify() {
        let mut f = FieldSpec::new("standard stop=english".parse::<Analyzer>().unwrap());
        (f.positions, f.gaps) = (true, bitbm25::PositionGaps::Preserve);
        let s = Schema::new(SchemaId::default(), vec![f.clone(), FieldSpec::new(Analyzer::whitespace())], [K::Int, K::Keyword].into_iter().map(|k| ColumnSpec::new(k, false)).collect());
        let mut rows = oracle::random_rows(92, &s, 3_000);
        for (i, r) in rows.iter_mut().enumerate().filter(|(i, _)| i % 5 == 0) {
            r.texts[0] = Some(vec!["the".into(), "and".into(), format!("t{}", i % 7)]); // stopwords: gaps
        }
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        let reopen = |bytes: Vec<u8>| {
            let words: Vec<u64> = bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
            struct W(Vec<u64>, usize);
            impl AsRef<[u8]> for W {
                fn as_ref(&self) -> &[u8] {
                    // SAFETY: the words hold at least .1 bytes
                    unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
                }
            }
            let n = bytes.len();
            Segment::from_bytes(Arc::new(W(words, n))).unwrap()
        };
        let mut bytes = Vec::new();
        bitbm25::Merge::new(parts.clone()).unwrap().write_to(&mut bytes).unwrap();
        reopen(bytes).verify_deep().unwrap();
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in &rows[..500] {
            let els: Vec<Vec<&str>> = r.texts.iter().map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
            let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
            b.add_row(r.id, &texts, &r.values).unwrap();
        }
        let mut bytes = Vec::new();
        b.write_to(&mut bytes).unwrap();
        reopen(bytes).verify_deep().unwrap();
    }

    /// Follow-up 1: an OR of term leaves over two fields with their own k1, b and lengths ranks as
    /// one OR, each term with its field's constants: pruned = exhaustive, the oracle agrees, over
    /// parts whose average lengths differ, with boosts, a term shared by two leaves of one field,
    /// and statistics from outside (a tenfold average length).
    #[test]
    fn cross_field_or() {
        let mut f1 = FieldSpec::new(Analyzer::whitespace());
        f1.params = bitbm25::Params { k1: 0.6, b: 0.3 };
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace()), f1], vec![]);
        let rows = oracle::random_rows(93, &s, 6_000);
        let parts: Vec<Part> = [&rows[..1_000], &rows[1_000..]].iter().map(|c| build_rows(&s, c)).collect();
        let boost = |q: Query, w: f32| Query::Boost(Box::new(q), w);
        for (p, leaves) in [
            (Pred::Or(vec![leaf(0, Query::Or(vec![t("t1"), t("t2")])), leaf(1, Query::Or(vec![t("t1"), t("t3")]))]), 2),
            (Pred::Or(vec![leaf(0, boost(t("t4"), 3.0)), leaf(1, Query::Or(vec![t("t4"), boost(t("t5"), 0.25)])), leaf(0, Query::Or(vec![t("t4"), t("t6")]))]), 3),
            (Pred::Or(vec![leaf(0, t("t0")), leaf(1, t("t0"))]), 2),
        ] {
            agree(&s, &rows, &parts, &p, "tree", leaves);
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            let mut st = search.stats().unwrap();
            st.fields.values_mut().for_each(|f| f.total_len *= 10);
            let s2 = search.with_stats(st);
            for k in [1, 10, 200] {
                assert_eq!(s2.top_k(k).unwrap(), oracle::top_k_exhaustive(&s2, k).unwrap(), "{p:?} k={k}");
            }
        }
    }

    /// Codex r3 #1: trees nested far past the limits are refused (query-too-deep), not a stack
    /// overflow: a Pred of NOTs, and a leaf query of boosts.
    #[test]
    fn deep_trees_are_refused() {
        let (_, _, parts) = setup();
        let mut p = leaf(0, t("t1"));
        for _ in 0..100_000 {
            p = Pred::Not(Box::new(p));
        }
        let e = Search::new(parts.clone(), Pred::And(vec![leaf(0, t("t2")), p])).err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let mut q = t("t1");
        for _ in 0..100_000 {
            q = Query::Boost(Box::new(q), 1.0);
        }
        assert!(q.check().is_err());
        let e = Search::new(parts, leaf(0, q)).err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// Codex r3 #6: the oracle adds each term's contribution to one accumulator, as the engine
    /// does, and skips terms a row lacks (with k1 = 0 they were 0/0).
    #[test]
    fn oracle_accumulates_per_term() {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.params = bitbm25::Params { k1: 0.0, b: 0.75 };
        let s = Schema::new(SchemaId::default(), vec![f], vec![]);
        let row = |id: u64, text: &str| bitbm25::oracle::Row { id, texts: vec![Some(text.split(' ').map(String::from).collect())], values: vec![], excluded: false };
        let rows = vec![row(1, "a b c"), row(2, "a"), row(3, "b")];
        let parts = vec![build_rows(&s, &rows)];
        let a = 2f32.powi(100);
        let boost = |q: Query, w: f32| Query::Boost(Box::new(q), w);
        for p in [
            Pred::And(vec![leaf(0, boost(t("a"), a)), leaf(0, Query::Or(vec![boost(t("b"), -a), t("c")]))]),
            leaf(0, Query::Or(vec![t("a"), t("b")])),
        ] {
            let want = oracle::search(&rows, &s, &p, &[]);
            assert!(want.iter().all(|w| w.1.is_finite()), "{p:?}: {want:?}");
            let got = Search::new(parts.clone(), p.clone()).unwrap().top_k(10).unwrap();
            oracle::check_ranking(&got, &want, 10).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        }
    }

    /// Codex r3 #8: an empty merge under a schema writes that schema's segment: its identity,
    /// fields and columns.
    #[test]
    fn empty_merge_keeps_its_schema() {
        let s = Arc::new(Schema::new(SchemaId { base: 42, paths: 0 }, vec![], vec![ColumnSpec::new(K::Int, false)]));
        let mut bytes = Vec::new();
        bitbm25::Merge::in_schema(s.clone(), vec![]).unwrap().write_to(&mut bytes).unwrap();
        let words: Vec<u64> = bytes.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
        struct W(Vec<u64>, usize);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                // SAFETY: the words hold at least .1 bytes
                unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
            }
        }
        let n = bytes.len();
        let seg = Segment::from_bytes(Arc::new(W(words, n))).unwrap();
        let info = seg.info();
        assert_eq!((info.schema, info.fields, info.columns, info.rows), (s.id, 0, 1, 0));
        let p = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Eq, value: Value::Int(1) });
        assert_eq!(Search::in_schema(s, vec![Part::new(seg, None)], p).unwrap().count(&mut AllVisible).unwrap(), 0);
    }

    /// Codex r3 #7 (the parent's ruling): every path scores a query alike, bit for bit: a cursor's
    /// first k hits are `top_k(k)`, for boosted folds and cross-field ORs too, and an ordered-by-
    /// score search agrees.
    #[test]
    fn paths_score_bit_for_bit() {
        let (_, _, parts) = setup();
        let boost = |q: Query, w: f32| Query::Boost(Box::new(q), w);
        let (sc, _, _) = setup();
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let random: Vec<Pred> = (0..120).map(|seed| oracle::random_pred(seed, &sc, &vocab)).collect();
        for p in [
            Pred::Or(vec![leaf(0, boost(t("t1"), 7.0)), leaf(0, t("t2"))]),
            Pred::Or(vec![leaf(0, boost(t("t1"), 0.3)), leaf(1, Query::Or(vec![boost(t("t2"), 3.7), t("t3")]))]),
            Pred::And(vec![leaf(0, boost(t("t1"), 1.9)), leaf(0, boost(t("t2"), 0.7))]),
            Pred::Or(vec![leaf(0, t("t1")), leaf(1, t("t1"))]),
        ]
        .into_iter()
        .chain(random)
        {
            let Ok(search) = Search::new(parts.clone(), p.clone()) else { continue };
            for k in [1, 10, 100] {
                let top = search.top_k(k).unwrap();
                let cur: Vec<(u64, f32)> = search.clone().cursor().take(k).map(Result::unwrap).collect();
                assert_eq!(bits(&top), bits(&cur), "{p:?} k={k}: cursor");
                let ordered = search.clone().order(vec![SortKey::Score]).unwrap().top_k(k).unwrap();
                assert_eq!(bits(&top), bits(&ordered), "{p:?} k={k}: ordered");
            }
        }
    }

    fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
        h.iter().map(|&(id, s)| (id, s.to_bits())).collect()
    }

    /// Codex r3 #7 (the parent's ruling): a score is f32, each term's contribution computed in
    /// f32, so where large contributions cancel it is exact to a share of their magnitudes, not of
    /// the result: the oracle's bound is relative to those (`check_ranking_mass`).
    #[test]
    fn cancellation_within_the_contributions_bound() {
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![]);
        let row = |id: u64, text: &str| bitbm25::oracle::Row { id, texts: vec![Some(text.split(' ').map(String::from).collect())], values: vec![], excluded: false };
        let rows = vec![row(1, "a"), row(2, "b c d")];
        let parts = vec![build_rows(&s, &rows)];
        let p = Pred::And(vec![leaf(0, Query::Boost(Box::new(t("a")), 1_048_576.0)), Pred::Leaf { field: 0, query: Query::All, weight: Weighting::Constant(-913_713.44) }]);
        let got = Search::new(parts, p.clone()).unwrap().top_k(10).unwrap();
        let want = oracle::search_mass(&rows, &s, &p, &[]);
        assert!(want[0].2 > 1e6, "contributions of a million cancel: {want:?}");
        oracle::check_ranking_mass(&got, &want, 10).unwrap();
    }

    /// Foundation revision 5: a term written twice counts twice. A leaf's weight for a term is
    /// the sum over its scoring occurrences of the boosts' product above each, on every path:
    /// `"t1 t2"^3 OR (t1 AND t2)` scores as `(t1 AND t2)^4`, and `t1 t1` as `t1^2`, bit for bit;
    /// a pattern never adds to a term the query names (`t1 OR t1*` is `t1 OR t10 OR …`).
    #[test]
    fn additive_weights() {
        let (s, rows, parts) = setup();
        let boost = |q: Query, w: f32| Query::Boost(Box::new(q), w);
        let both = || Query::And(vec![t("t1"), t("t2")]);
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let t1x: Vec<Query> = vocab.iter().filter(|w| w.starts_with("t1")).map(|w| t(w)).collect();
        for (a, b) in [
            (Query::Or(vec![boost(Query::Phrase(vec!["t1".into(), "t2".into()]), 3.0), both()]), boost(both(), 4.0)),
            (Query::Or(vec![t("t1"), t("t1")]), boost(t("t1"), 2.0)),
            (Query::Or(vec![t("t3"), boost(t("t3"), 0.5), Query::And(vec![t("t3"), Query::Not(Box::new(t("t4")))])]), boost(t("t3"), 2.5)),
            (Query::Or(vec![t("t1"), Query::Prefix("t1".into())]), Query::Or(t1x.clone())),
            (Query::Or(vec![Query::Prefix("t1".into()), Query::Prefix("t1".into())]), Query::Or(t1x.clone())),
        ] {
            for k in [1, 10, 1_000] {
                let (x, y) = (Search::new(parts.clone(), leaf(0, a.clone())).unwrap(), Search::new(parts.clone(), leaf(0, b.clone())).unwrap());
                let got = x.top_k(k).unwrap();
                assert_eq!(bits(&got), bits(&y.top_k(k).unwrap()), "{a:?} vs {b:?} k={k}");
                let cur: Vec<(u64, f32)> = x.clone().cursor().take(k).map(Result::unwrap).collect();
                assert_eq!(bits(&got), bits(&cur), "{a:?}: cursor");
                let ordered = x.clone().order(vec![SortKey::Score]).unwrap().top_k(k).unwrap();
                assert_eq!(bits(&got), bits(&ordered), "{a:?}: ordered");
                oracle::check_ranking(&got, &oracle::search(&rows, &s, &leaf(0, a.clone()), &[]), k).unwrap_or_else(|e| panic!("{a:?}: {e}"));
                // beside another field's leaf: the tree's paths (general, or the ranked OR's)
                let beside = |q: &Query| Pred::Or(vec![leaf(0, q.clone()), leaf(1, t("t5"))]);
                let got = Search::new(parts.clone(), beside(&a)).unwrap().top_k(k).unwrap();
                assert_eq!(bits(&got), bits(&Search::new(parts.clone(), beside(&b)).unwrap().top_k(k).unwrap()), "{a:?} vs {b:?} k={k}: in a tree");
                oracle::check_ranking(&got, &oracle::search(&rows, &s, &beside(&a), &[]), k).unwrap_or_else(|e| panic!("{a:?} in a tree: {e}"));
            }
        }
    }

    #[test]
    fn same_field_leaves() {
        let (s, rows, parts) = setup();
        for p in [
            Pred::Or(vec![leaf(0, t("t1")), leaf(0, Query::Or(vec![t("t2"), t("t5")]))]),
            Pred::And(vec![leaf(1, t("t1")), leaf(1, t("t2"))]),
            Pred::And(vec![leaf(0, Query::Phrase(vec!["t1".into(), "t2".into()])), leaf(0, t("t9"))]),
        ] {
            agree(&s, &rows, &parts, &p, "leaf", 2);
        }
        // under OR, a phrase leaf can hold its terms without matching: not folded, still exact
        let p = Pred::Or(vec![leaf(0, Query::Phrase(vec!["t1".into(), "t2".into()])), leaf(0, t("t9"))]);
        agree(&s, &rows, &parts, &p, "tree", 2);
        // a shared term, or two fields: not folded
        assert_eq!(Search::new(parts.clone(), Pred::Or(vec![leaf(0, t("t1")), leaf(0, t("t1"))])).unwrap().plan_kind(), "tree");
        assert_eq!(Search::new(parts.clone(), Pred::Or(vec![leaf(0, t("t1")), leaf(1, t("t2"))])).unwrap().plan_kind(), "tree");
    }
}

/// A build gives a set of rows one order, by length and then by id, whatever arrival, split and merges
/// brought them together. Every other segment keeps rows of one length as added, and every other merge
/// leaves them part after part.
mod one_order {
    use super::*;
    use bitbm25::{oracle::Row, ColumnKind, ColumnSpec, Merge};

    fn schema() -> Schema {
        let field = || {
            let mut f = FieldSpec::new(Analyzer::whitespace());
            f.positions = true;
            f
        };
        let columns = vec![ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Int, true)];
        let mut s = Schema::new(SchemaId { base: 77, paths: 0 }, vec![field(), field()], columns);
        s.order_field = Some(0); // a host records it at the first build
        s
    }

    fn bytes(s: &Segment) -> Vec<u8> {
        let mut out = Vec::new();
        s.write_to(&mut out).unwrap();
        out
    }

    fn scratch() -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0); // the tests run at once
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bitbm25-one-order-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A segment of `rows`, as a build writes its files.
    fn built(s: &Schema, rows: &[Row]) -> Part {
        build_rows_with(s, rows, Builder::as_one_build)
    }

    /// How many tokens `r` has in the first field.
    fn length(r: &Row) -> usize {
        r.texts[0].iter().flatten().map(|t| t.split_whitespace().count()).sum()
    }

    /// The parts merged as a build merges its files: the same bytes in memory and under a scratch
    /// directory, on one thread and on three.
    fn one_build(s: &Schema, parts: &[Part]) -> Segment {
        let dir = scratch();
        let merge = |threads: usize| Merge::in_schema(s.clone().into(), parts.to_vec()).unwrap().as_one_build().threads(threads);
        let seg = merge(1).finish().unwrap();
        for threads in [1, 3] {
            let mut out = Vec::new();
            merge(threads).scratch(&dir).write_to(&mut out).unwrap();
            assert!(out == bytes(&seg), "{threads} threads");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        seg
    }

    /// The parts merged as an inserter and VACUUM merge segments, by a prepared merge, on one thread
    /// and on three; a merge that isn't prepared gives the same bytes.
    fn later(s: &Schema, parts: &[Part]) -> Segment {
        let dir = scratch();
        let merge = |threads: usize| Merge::in_schema(s.clone().into(), parts.to_vec()).unwrap().threads(threads);
        let seg = merge(1).finish().unwrap();
        for threads in [1, 3] {
            let (mut out, mut prepared) = (Vec::new(), Vec::new());
            merge(threads).scratch(&dir).write_to(&mut out).unwrap();
            merge(threads).scratch(&dir).prepare().unwrap().assemble().unwrap().copy_to(&mut prepared, &|| false).unwrap();
            assert!(out == bytes(&seg), "{threads} threads");
            assert!(prepared == bytes(&seg), "prepared, {threads} threads");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        seg
    }

    fn order(s: &Segment) -> Vec<u64> {
        s.live_ids(None).collect()
    }

    /// `rows` as the scanners of a parallel build take them: `chunk` rows at a time to whichever of
    /// `n` asks next (by `seed`), each scanner's rows in the order it got them.
    fn dealt(rows: &[Row], n: usize, chunk: usize, seed: u64) -> Vec<Vec<Row>> {
        let mut to = vec![Vec::new(); n];
        for (i, c) in rows.chunks(chunk).enumerate() {
            let turn = (i as u64 + 1).wrapping_mul(seed | 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
            to[turn as usize % n].extend_from_slice(c);
        }
        to
    }

    /// An index with a text column; one of only jsonb columns, whose schema names no order field (its
    /// two fields are about as long, so parts of it pick either); and one without text.
    #[test]
    fn whatever_the_split() {
        let (text, mut paths, mut columns) = (schema(), schema(), schema());
        paths.order_field = None;
        (columns.order_field, columns.fields) = (None, vec![]);
        let mut other: Vec<String> = Vec::new(); // the ways that gave another segment
        for (what, s) in [("text", text), ("paths", paths), ("columns", columns)] {
            let rows: Vec<Row> = oracle::random_rows(311, &s, 3_000);
            let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
            assert!(live.len() < rows.len());
            let part = |rows: &[Row]| built(&s, rows);
            let want = bytes(&part(&live).segment);
            let mut picks = std::collections::BTreeSet::new(); // the parts' order fields
            let mut check = |how: String, got: &Segment| {
                if bytes(got) != want {
                    other.push(format!("{what}: {how}"));
                }
            };
            let mut shuffled = live.clone();
            shuffled.sort_by_key(|r| r.id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            check("added in another order".into(), &part(&shuffled).segment);
            // parts appended one after another, then parts whose rows lie among each other's: merged at
            // once, in two merges, and the last part first. Excluded rows are left out.
            let appended: Vec<Vec<Row>> = rows.chunks(700).map(<[Row]>::to_vec).collect();
            for (split, rows) in [("appended", appended), ("two scanners", dealt(&rows, 2, 64, 5)), ("five scanners", dealt(&rows, 5, 9, 7)), ("row by row", dealt(&rows, 3, 1, 11))] {
                let mut parts: Vec<Part> = rows.iter().map(|r| part(r)).collect();
                picks.extend(parts.iter().map(|p| p.segment.info().order_field));
                check(format!("{split}, merged"), &one_build(&s, &parts));
                let first = Part::new(one_build(&s, &parts[..2]), None);
                let twice: Vec<Part> = std::iter::once(first).chain(parts[2..].iter().cloned()).collect();
                check(format!("{split}, in two merges"), &one_build(&s, &twice));
                parts.reverse();
                check(format!("{split}, the last first"), &one_build(&s, &parts));
            }
            assert_eq!(picks.len(), if what == "paths" { 2 } else { 1 }, "{what}: the parts' order fields");
        }
        assert!(other.is_empty(), "{other:#?}");
    }

    /// Rows whose ids come out of order, as an INSERT's do where the heap reused freed pages, keep their
    /// order among equal lengths, and without text altogether: a term's postings needn't be put in order
    /// again. The bytes are those written before any segment ordered rows by id.
    #[test]
    fn a_segment_keeps_equal_lengths_as_added() {
        let mut s = schema();
        let (old, mut rows, _) = earlier(&s);
        let at: std::collections::HashMap<u64, usize> = order(&old).into_iter().zip(0..).collect();
        rows.sort_by_key(|r| (std::cmp::Reverse(length(r)), at[&r.id])); // the longest first, equal lengths as `old` has them
        assert!(!rows.is_sorted_by_key(|r| (std::cmp::Reverse(length(r)), r.id)), "equal lengths out of the order of their ids");
        assert!(bytes(&build_rows(&s, &rows).segment) == bytes(&old));
        (s.fields, s.order_field) = (vec![], None);
        let seg = build_rows(&s, &rows).segment;
        assert_eq!(order(&seg), rows.iter().map(|r| r.id).collect::<Vec<_>>());
        assert_eq!(seg.info().tuning, "order=added");
    }

    /// A build's segment of those rows has them in the order of their ids.
    #[test]
    fn a_builds_segment_puts_equal_lengths_by_id() {
        let mut s = schema();
        let (_, mut rows, _) = earlier(&s);
        rows.sort_by_key(|r| r.id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let seg = built(&s, &rows).segment;
        rows.sort_by_key(|r| (length(r), r.id));
        assert_eq!(order(&seg), rows.iter().map(|r| r.id).collect::<Vec<_>>());
        rows.reverse();
        (s.fields, s.order_field) = (vec![], None);
        let seg = built(&s, &rows).segment;
        rows.sort_by_key(|r| r.id);
        assert_eq!(order(&seg), rows.iter().map(|r| r.id).collect::<Vec<_>>());
        assert_eq!(seg.info().tuning, "order=length");
    }

    /// Three parts whose ids lie among each other's, as where the heap reused freed pages, rows of 1 to 3
    /// words in each, some excluded; and each row's words by its id.
    fn ids_among() -> (Schema, Vec<Part>, impl Fn(u64) -> usize) {
        let s = schema();
        let words = |id: u64| 1 + (id * 7 % 11 % 3) as usize;
        let row = |id: u64| Row { id, texts: vec![Some(vec![vec!["x"; words(id)].join(" ")]), None], values: vec![], excluded: id % 13 == 0 };
        let parts = (0..3).map(|k| build_rows(&s, &(0..600).filter(|id| id * 5 % 7 % 3 == k).map(row).collect::<Vec<_>>())).collect();
        (s, parts, words)
    }

    /// An inserter's and VACUUM's merges leave rows of one length part after part, each part's in its own
    /// order, wherever their ids lie: ordering them by id would cost each such merge more.
    #[test]
    fn later_merges_leave_equal_lengths_part_after_part() {
        let (s, parts, words) = ids_among();
        let mut want: Vec<u64> = parts.iter().flat_map(|p| p.segment.live_ids(p.exclusion.as_ref()).collect::<Vec<_>>()).collect();
        want.sort_by_key(|&id| words(id)); // (stable)
        assert!(!want.is_sorted_by_key(|&id| (words(id), id)), "the parts' ids lie among each other's");
        assert_eq!(order(&later(&s, &parts)), want);
    }

    /// A build's merge of those parts puts them in the order of their ids. No prepared merge does.
    #[test]
    fn a_builds_merge_puts_equal_lengths_by_id() {
        let (s, parts, words) = ids_among();
        let mut want: Vec<u64> = parts.iter().flat_map(|p| p.segment.live_ids(p.exclusion.as_ref()).collect::<Vec<_>>()).collect();
        want.sort_by_key(|&id| (words(id), id));
        assert_eq!(order(&one_build(&s, &parts)), want);
        let e = Merge::in_schema(s.into(), parts).unwrap().as_one_build().scratch(&std::env::temp_dir()).prepare().err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// Those merges don't order rows anew either where the schema names no order field: most rows are in
    /// the first part, whose field they keep; rows without text stay part after part. A build's does.
    #[test]
    fn later_merges_keep_the_parts_order_field() {
        let mut s = schema();
        s.order_field = None;
        let row = |id: u64, a: &str, b: &str| Row { id, texts: vec![Some(vec![a.into()]), Some(vec![b.into()])], values: vec![], excluded: false };
        // the first part's `a` is the longer, the second's and all rows' `b`
        let parts = [build_rows(&s, &[row(1, "x x", "y"), row(4, "x", "y"), row(5, "x", "y")]), build_rows(&s, &[row(2, "x", "y y y y y"), row(3, "x", "y y y y y")])];
        let (kept, anew) = (later(&s, &parts), one_build(&s, &parts));
        assert_eq!((kept.info().order_field, order(&kept)), (Some(0), vec![4, 5, 2, 3, 1]));
        assert_eq!((anew.info().order_field, order(&anew)), (Some(1), vec![1, 4, 5, 2, 3]));
        s.fields = vec![];
        let rows = |ids: &[u64]| ids.iter().map(|&id| Row { id, texts: vec![], values: vec![], excluded: false }).collect::<Vec<_>>();
        let (first, second) = (built(&s, &rows(&[1, 4, 5])), rows(&[2, 3]));
        assert_eq!(order(&later(&s, &[first.clone(), build_rows(&s, &second)])), [1, 4, 5, 2, 3]);
        assert_eq!(order(&one_build(&s, &[first, built(&s, &second)])), [1, 2, 3, 4, 5]);
    }

    /// A part built before any row had the path that is the longest over all of them: its rows are ordered
    /// by another path, so a build's merge orders them anew. (`CREATE INDEX CONCURRENTLY` cuts its files
    /// where a row brings a new path.)
    #[test]
    fn a_part_without_the_longest_field() {
        let (mut before, mut s) = (schema(), schema());
        before.fields.truncate(1);
        s.id.paths = 1;
        (before.order_field, s.order_field) = (None, None);
        let row = |id: u64, texts: &[Option<&str>]| Row { id, texts: texts.iter().map(|t| t.map(|t| vec![t.to_string()])).collect(), values: vec![], excluded: false };
        let parts = [built(&before, &[row(1, &[Some("x x")]), row(2, &[Some("x")])]), built(&s, &[row(3, &[Some("x"), Some("y y y y y")])])];
        assert_eq!(order(&parts[0].segment), [2, 1]);
        let whole = built(&s, &[row(1, &[Some("x x"), None]), row(2, &[Some("x"), None]), row(3, &[Some("x"), Some("y y y y y")])]);
        let merged = one_build(&s, &parts);
        assert_eq!(order(&merged), [1, 2, 3]);
        assert!(bytes(&merged) == bytes(&whole.segment));
    }

    /// `order=added` is a host's wish, without text as with it, and in a build: rows stay as added, part
    /// after part.
    #[test]
    fn as_added_is_as_added() {
        for fields in [2, 0] {
            let mut s = schema();
            s.fields.truncate(fields);
            s.order_field = (fields > 0).then_some(0);
            let mut o = BuildOptions::default();
            (o.schema, o.tuning) = (Some(s.clone()), "order=added".into());
            let ids: Vec<u64> = (0..500u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32).collect();
            for (merge, set) in [(later as fn(&Schema, &[Part]) -> Segment, (|b| b) as fn(Builder) -> Builder), (one_build, Builder::as_one_build)] {
                let part = |ids: &[u64]| {
                    let mut b = set(Builder::new(o.clone()).unwrap());
                    ids.iter().for_each(|&id| b.add_row(id, &[], &[]).unwrap());
                    Part::new(b.finish().unwrap(), None)
                };
                assert_eq!(order(&part(&ids).segment), ids, "{fields} fields");
                assert_eq!(order(&merge(&s, &[part(&ids[..200]), part(&ids[200..])])), ids, "{fields} fields");
            }
        }
    }

    /// Two rows of three of `random_rows(312, .., 900)`, as three scanners of a build left them before
    /// equal lengths went by id (commit 1bf03621): each scanner's rows of a length after another's.
    fn earlier(s: &Schema) -> (Segment, Vec<Row>, Vec<Row>) {
        let rows: Vec<Row> = oracle::random_rows(312, s, 900).into_iter().map(|r| Row { excluded: false, ..r }).collect();
        let (new, old): (Vec<_>, Vec<_>) = rows.into_iter().enumerate().partition(|(i, _)| i % 3 == 0);
        let of = |v: Vec<(usize, Row)>| v.into_iter().map(|(_, r)| r).collect::<Vec<Row>>();
        (Segment::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ties_by_arrival.seg")).unwrap(), of(old), of(new))
    }

    /// A segment from before equal lengths went by id merges as it did: its rows keep their own order,
    /// new ones fall among them by length and part (in a merge asked to order them as one build's, by
    /// length and id), and every answer is right.
    #[test]
    fn an_earlier_segment_keeps_its_own_order() {
        let s = schema();
        let (old, old_rows, new_rows) = earlier(&s);
        let len: std::collections::HashMap<u64, usize> = old_rows.iter().chain(&new_rows).map(|r| (r.id, length(r))).collect();
        assert!(order(&old).is_sorted_by_key(|id| len[id]) && !order(&old).is_sorted_by_key(|id| (len[id], *id)), "by length, equal lengths not by id");
        for merge in [later, one_build] {
            assert!(bytes(&merge(&s, &[Part::new(old.clone(), None)])) == bytes(&old), "alone, with nothing to drop, it is copied");
        }
        let gone = |id: u64| id % 7 == 0;
        let old_part = Part::new(old.clone(), Some(old.exclude(None, gone).unwrap()));
        let new: Vec<Part> = new_rows.chunks(100).map(|c| build_rows(&s, c)).collect();
        for (at, merge) in (0..=new.len()).flat_map(|at| [(at, later as fn(&Schema, &[Part]) -> Segment), (at, one_build)]) {
            let mut parts = new.clone();
            parts.insert(at, old_part.clone());
            let got = merge(&s, &parts);
            got.verify_deep().unwrap();
            let ids = order(&got);
            assert!(ids.is_sorted_by_key(|id| len[id]));
            for p in &parts {
                let own: Vec<u64> = p.segment.live_ids(p.exclusion.as_ref()).collect();
                let of_it: std::collections::HashSet<u64> = own.iter().copied().collect();
                assert_eq!(ids.iter().copied().filter(|id| of_it.contains(id)).collect::<Vec<_>>(), own, "each input's rows in its order");
            }
            let live: Vec<Row> = old_rows.iter().filter(|r| !gone(r.id)).chain(&new_rows).cloned().collect();
            assert_eq!(ids.len(), live.len());
            let parts = [Part::new(got, None)];
            for seed in 0..30 {
                let p = oracle::random_pred(seed, &s, &(0..30).map(|i| format!("t{i}")).collect::<Vec<_>>());
                let want = oracle::search(&live, &s, &p, &[]);
                let search = Search::in_schema(s.clone().into(), parts.to_vec(), p.clone()).unwrap();
                oracle::check_ranking(&search.top_k(20).unwrap(), &want, 20).unwrap_or_else(|e| panic!("{p:?}: {e}"));
                assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
            }
        }
    }
}
