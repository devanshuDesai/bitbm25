//! Piece 1+2, the query language (`docs/superpowers/specs/2026-12-03-query-language-design.md`):
//! TINQL's positional and pattern constructs, through the public API.

use std::sync::Arc;

use bitbm25::{oracle, Analyzer, BuildOptions, Builder, Part, Query, Search, Segment};

fn segment(docs: &[String]) -> Segment {
    let mut o = BuildOptions::default();
    (o.analyzer, o.positions) = (Analyzer::whitespace(), true);
    let mut b = Builder::new(o).unwrap();
    for (i, d) in docs.iter().enumerate() {
        b.add(i as u64, d).unwrap();
    }
    b.finish().unwrap()
}

fn id(e: &std::io::Error) -> &'static str {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) => id,
        _ => "",
    }
}

/// Every limit is in `check`, which every search runs: a host building a `Query` by hand can't
/// skip the parser's bounds. A fuzzy literal past 256 characters is refused; any distance on a
/// shorter one is fine (its work per term is bounded by the literal's length).
#[test]
fn hand_built_patterns_are_bounded() {
    let parts = vec![Part::new(segment(&oracle::corpus(500, 3, 20)), None)];
    let fuzzy = |term: String, distance| Query::Fuzzy { term, distance, prefix: 0, transpositions: false };
    let e = Search::new(parts.clone(), fuzzy("t".repeat(257), 2)).err().expect("refused");
    assert_eq!(id(&e), "value-out-of-range");
    let e = Search::new(parts.clone(), fuzzy("t".repeat(100_000), u32::MAX)).err().expect("refused");
    assert_eq!(id(&e), "value-out-of-range");
    for d in [3, 50, 10_000, u32::MAX] {
        let s = Search::new(parts.clone(), fuzzy("t".repeat(256), d)).unwrap();
        s.top_k(10).unwrap();
    }
    let e = Search::new(parts.clone(), Query::Wildcard("t*".repeat(200))).err().expect("refused");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    let _ = Arc::new(());
}

mod engine {
    use super::*;
    use bitbm25::oracle::Row;
    use bitbm25::{AllVisible, FieldSpec, PosFilter, PositionGaps, Pred, Schema, SchemaId, Span, Weighting};
    use std::collections::BTreeSet;
    use std::ops::ControlFlow;

    pub(crate) fn schema(fields: usize, gaps: PositionGaps, positions: bool) -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        (f.positions, f.gaps) = (positions, gaps);
        Schema::new(SchemaId { base: 11, paths: 0 }, vec![f; fields], vec![])
    }

    /// A segment of `rows` under `s`, its excluded rows left out.
    pub(crate) fn build_rows(s: &Schema, rows: &[Row]) -> Part {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
            let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
            b.add_row(r.id, &texts, &[]).unwrap();
        }
        let seg = b.finish().unwrap();
        let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
        Part::new(seg, Some(ex))
    }

    pub(crate) fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
        h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
    }

    /// The engine agrees with the oracle on `p`: ranking, pruned = exhaustive bit for bit, count
    /// and the matching ids. Returns how many rows matched.
    pub(crate) fn agree(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred) -> usize {
        let search = Search::new(parts.to_vec(), p.clone()).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let want = oracle::search(rows, s, p, &[]);
        for k in [1, 10] {
            let got = search.top_k(k).unwrap();
            oracle::check_ranking(&got, &want, k).unwrap_or_else(|e| panic!("{p:?} k {k}: {e}"));
            assert_eq!(bits(&got), bits(&oracle::top_k_exhaustive(&search, k).unwrap()), "{p:?} k {k}");
        }
        assert_eq!(search.count(&mut AllVisible).unwrap(), want.len() as u64, "{p:?}");
        let mut ids = BTreeSet::new();
        search
            .for_each(|id| {
                ids.insert(id);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(ids, want.iter().map(|h| h.0).collect::<BTreeSet<u64>>(), "{p:?}");
        want.len()
    }

    pub(crate) struct Rng(pub(crate) u64);
    impl Rng {
        pub(crate) fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }
    }

    fn unscored(q: Query) -> Query {
        Query::Unscored { inner: Box::new(q), src: None }
    }

    /// A span slot's query: a term (skewed low), an unscored pattern, or a fuzzy literal.
    fn slot(r: &mut Rng) -> Query {
        let t = |r: &mut Rng| format!("t{}", r.next(12));
        match r.next(10) {
            0 => unscored(Query::Prefix(format!("t{}", 1 + r.next(3)))),
            1 => unscored(Query::Range { lower: Some(t(r)), upper: Some(t(r)) }),
            2 => unscored(Query::Regex(format!("t{}.?", r.next(3)))),
            3 => {
                let lit = t(r);
                Query::Or(vec![Query::Term(lit.clone()), unscored(Query::Fuzzy { term: lit, distance: 1, prefix: 1, transpositions: false })])
            }
            _ => Query::Term(t(r)),
        }
    }

    fn span(r: &mut Rng, depth: u32) -> Span {
        use Span::*;
        if depth == 0 || r.next(3) == 0 {
            return match r.next(14) {
                0 => AllAt(vec![slot(r), slot(r)]),
                1 => Empty,
                _ => Slot(slot(r)),
            };
        }
        let b = |r: &mut Rng| Box::new(span(r, depth - 1));
        let kids = |r: &mut Rng| (0..1 + r.next(3)).map(|_| span(r, depth - 1)).collect::<Vec<_>>();
        let n = r.next(5) as u32;
        match r.next(13) {
            0 => Or(kids(r)),
            1 => Ordered(kids(r)),
            2 => Unordered(kids(r)),
            3 | 4 => Gaps { lo: n % 2, hi: n % 2 + r.next(4) as u32, inner: Box::new(if r.next(2) == 0 { Ordered(kids(r)) } else { Unordered(kids(r)) }) },
            5 => MaxWidth(1 + n, b(r)),
            6 => Window([PosFilter::FirstWords(n + 1), PosFilter::LastWords(n + 1), PosFilter::FirstPct(n * 25), PosFilter::MiddlePct(n * 25), PosFilter::Words(n, n + 3)][r.next(5) as usize], b(r)),
            7 => Containing(b(r), b(r)),
            8 => NotContainedBy(b(r), b(r)),
            9 => Overlapping(b(r), b(r)),
            10 => NotContaining(Box::new(if r.next(3) == 0 { Whole } else { span(r, depth - 1) }), b(r)),
            11 => Before(b(r), b(r)),
            _ => After(b(r), b(r)),
        }
    }

    /// A leaf's query holding spans, unscored patterns and `*` among ordinary terms.
    pub(crate) fn query(r: &mut Rng) -> Query {
        let t = |r: &mut Rng| Query::Term(format!("t{}", r.next(15)));
        let one = |r: &mut Rng| match r.next(8) {
            0 => unscored(Query::AnyTerm),
            1 => unscored(Query::Prefix(format!("t{}", 1 + r.next(2)))),
            2 | 3 => t(r),
            _ => {
                let depth = 1 + r.next(3) as u32;
                Query::Span(Box::new(span(r, depth)))
            }
        };
        match r.next(5) {
            0 => Query::And(vec![one(r), one(r)]),
            1 => Query::Or(vec![one(r), one(r), t(r)]),
            2 => Query::And(vec![one(r), Query::Not(Box::new(one(r)))]),
            _ => one(r),
        }
    }

    #[test]
    fn engine_equals_oracle_spans() {
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            let s = schema(2, gaps, true);
            let rows = oracle::random_rows(21, &s, 3_000);
            let one = vec![build_rows(&s, &rows)];
            let three: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
            let mut r = Rng(0x2545F4914F6CDD1D);
            let (mut matched, mut tried) = (0, 0);
            for _ in 0..250 {
                let q = query(&mut r);
                let field = r.next(2) as u16;
                let p = Pred::Leaf { field, query: q, weight: Weighting::Bm25 };
                if Search::new(one.clone(), p.clone()).is_err() {
                    continue; // a query check refuses (a slot holding `*`-like shapes)
                }
                tried += 1;
                matched += (agree(&one, &s, &rows, &p) > 0) as usize;
                agree(&three, &s, &rows, &p);
            }
            assert!(tried > 200 && matched > 90, "{gaps:?}: {tried} tried, {matched} matched");
        }
    }

    #[test]
    fn any_term_without_positions() {
        let s = schema(1, PositionGaps::Collapse, false);
        let rows = oracle::random_rows(3, &s, 1_000);
        let parts = vec![build_rows(&s, &rows)];
        let leaf = |q: Query| Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 };
        assert!(agree(&parts, &s, &rows, &leaf(unscored(Query::AnyTerm))) > 500);
        agree(&parts, &s, &rows, &leaf(Query::And(vec![unscored(Query::AnyTerm), Query::Not(Box::new(Query::Term("t1".into())))])));
        let phrase = Query::Span(Box::new(Span::Gaps { lo: 0, hi: 1, inner: Box::new(Span::Ordered(vec![Span::Slot(Query::Term("t1".into())), Span::Slot(Query::Term("t2".into()))])) }));
        let e = Search::new(parts.clone(), leaf(phrase)).err().expect("refused");
        assert_eq!(id(&e), "phrase-needs-positions");
    }

    #[test]
    fn unscored_only_in_id_order() {
        let s = schema(1, PositionGaps::Collapse, true);
        let rows = oracle::random_rows(4, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        for q in [unscored(Query::Prefix("t1".into())), unscored(Query::AnyTerm), unscored(Query::Regex("t1.*".into()))] {
            let p = Pred::Leaf { field: 0, query: q.clone(), weight: Weighting::Bm25 };
            let search = Search::new(parts.clone(), p.clone()).unwrap();
            let top = search.top_k(50).unwrap();
            assert!(top.len() == 50 && top.windows(2).all(|w| w[0].0 < w[1].0) && top.iter().all(|h| h.1 == 0.0), "{q:?}");
            let streamed: Vec<(u64, f32)> = search.clone().cursor().take(50).map(Result::unwrap).collect();
            assert_eq!(streamed, top);
            agree(&parts, &s, &rows, &p);
        }
    }

    #[test]
    fn wide_expansion_limits() {
        // 70,000 distinct terms w00000.. in 7,000 rows of ten
        let docs: Vec<String> = (0..7_000).map(|i| (0..10).map(|j| format!("w{:05}", i * 10 + j)).collect::<Vec<_>>().join(" ")).collect();
        let parts = vec![Part::new(segment(&docs), None)];
        let src = Some(3..7);
        let wide = Query::Unscored { inner: Box::new(Query::Prefix("w".into())), src: src.clone() };
        let e = Search::new(parts.clone(), wide).err().expect("refused");
        assert_eq!(id(&e), "query-too-many-terms");
        assert!(matches!(bitbm25::diagnostic(&e), Some(bitbm25::Diagnostic::Refused { span, .. }) if *span == src));
        let ok = unscored(Query::Prefix("w0".into())); // 10,000 terms
        assert_eq!(Search::new(parts.clone(), ok).unwrap().count(&mut AllVisible).unwrap(), 1_000);
        let sixty = Query::Or((0..6).map(|d| unscored(Query::Prefix(format!("w{d}")))).collect()); // 60,000 terms
        assert_eq!(Search::new(parts.clone(), sixty).unwrap().count(&mut AllVisible).unwrap(), 6_000);
        // siblings and nested ORs share one budget, charged as terms are found: 70,000 is past it
        let pre = |d: u32| Query::Prefix(format!("w{d}"));
        let nested = unscored(Query::Or(vec![pre(0), pre(1), pre(2), Query::And(vec![Query::Or(vec![pre(3), pre(4), pre(5), pre(6)])])]));
        assert_eq!(id(&Search::new(parts.clone(), nested).err().expect("refused")), "query-too-many-terms");
        let siblings = Query::And(vec![unscored(Query::Or(vec![pre(0), pre(1), pre(2)])), unscored(Query::Or(vec![pre(3), pre(4), pre(5), pre(6)]))]);
        assert_eq!(id(&Search::new(parts.clone(), siblings).err().expect("refused")), "query-too-many-terms");
        let spans = Query::Span(Box::new(Span::Unordered((0..7).map(|d| Span::Slot(unscored(pre(d)))).collect())));
        assert_eq!(id(&Search::new(parts.clone(), spans).err().expect("refused")), "query-too-many-terms");
        let many = Query::Or((0..65).map(|i| unscored(Query::Prefix(format!("w{i:05}")))).collect());
        assert_eq!(id(&Search::new(parts.clone(), many).err().expect("refused")), "query-too-many-patterns");
        // the scored budget stays 8,192 for the core syntax's patterns
        let scored = Query::parse(&Analyzer::whitespace(), "w0*").unwrap();
        assert_eq!(id(&Search::new(parts.clone(), scored).err().expect("refused")), "query-too-many-terms");
    }
}
