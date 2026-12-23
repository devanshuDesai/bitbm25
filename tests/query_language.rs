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

pub(crate) mod engine {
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

    /// `Query::is_positional` is what the tree refuses on a field without positions, so a host
    /// answering a query row by row refuses it alike (QL ruling 34).
    #[test]
    fn is_positional_is_the_positions_refusal() {
        let (with, without) = (schema(1, PositionGaps::Collapse, true), schema(1, PositionGaps::Collapse, false));
        let rows = oracle::random_rows(5, &with, 300);
        let (a, b) = (vec![build_rows(&with, &rows)], vec![build_rows(&without, &rows)]);
        let phrase = |ts: &[&str]| Query::Phrase(ts.iter().map(|t| t.to_string()).collect());
        let mut r = Rng(0x9E3779B97F4A7C15);
        let mut qs: Vec<Query> = (0..400).map(|_| query(&mut r)).collect();
        qs.extend([phrase(&["t1"]), phrase(&["t1", "t2"]), Query::And(vec![Query::Term("t1".into()), phrase(&["t1", "t2"])]), Query::Boost(Box::new(phrase(&["t1", "t2"])), 2.0)]);
        let (mut yes, mut no) = (0, 0);
        for q in qs {
            let leaf = Pred::Leaf { field: 0, query: q.clone(), weight: Weighting::Bm25 };
            if Search::new(a.clone(), leaf.clone()).is_err() {
                continue; // refused for another reason
            }
            let refused = Search::new(b.clone(), leaf).err().is_some_and(|e| id(&e) == "phrase-needs-positions");
            assert_eq!(q.is_positional(), refused, "{q:?}");
            *(if refused { &mut yes } else { &mut no }) += 1;
        }
        assert!(yes > 50 && no > 50, "{yes} positional, {no} not");
    }

    /// Scoring patterns inside spans (hand-built; TINQL makes them unscored): under the additive
    /// rule an earlier pattern's term weighs 0 where a later one matches it again, which must not
    /// split structurally equal children of an `Unordered` into two groups.
    #[test]
    fn scoring_patterns_in_spans() {
        let s = schema(1, PositionGaps::Collapse, true);
        let rows = oracle::random_rows(8, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        let slot = |q: Query| Span::Slot(q);
        let leaf = |sp: Span| Pred::Leaf { field: 0, query: Query::Span(Box::new(sp)), weight: Weighting::Bm25 };
        let prefix = || slot(Query::Prefix("t1".into()));
        for kids in [vec![prefix(), prefix()], vec![slot(Query::Term("t1".into())), prefix()], vec![prefix(), slot(Query::Term("t10".into())), prefix()]] {
            agree(&parts, &s, &rows, &leaf(Span::Unordered(kids.clone())));
            agree(&parts, &s, &rows, &leaf(Span::Gaps { lo: 0, hi: 3, inner: Box::new(Span::Unordered(kids)) }));
        }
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

    /// Errors found while a search is built name their leaf (depth-first), so a host can point at
    /// that leaf's query text.
    #[test]
    fn build_errors_name_their_leaf() {
        let docs: Vec<String> = (0..7_000).map(|i| (0..10).map(|j| format!("w{:05}", i * 10 + j)).collect::<Vec<_>>().join(" ")).collect();
        let parts = vec![Part::new(segment(&docs), None)];
        let leaf_of = |e: &std::io::Error| match bitbm25::diagnostic(e) {
            Some(bitbm25::Diagnostic::Refused { values, .. }) => values.iter().find(|(k, _)| *k == "leaf").map(|(_, v)| v.clone()),
            _ => None,
        };
        let wide = || unscored(Query::Prefix("w".into())); // past 65,536 terms
        let leaf = |q: Query| Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 };
        let e = Search::new(parts.clone(), wide()).err().expect("refused");
        assert_eq!((id(&e), leaf_of(&e).as_deref()), ("query-too-many-terms", Some("0")));
        let e = Search::new(parts.clone(), Pred::Or(vec![leaf(Query::Term("w00001".into())), leaf(wide())])).err().expect("refused");
        assert_eq!(leaf_of(&e).as_deref(), Some("1"));
        let e = Search::new(parts.clone(), Pred::And(vec![leaf(Query::Term("w00001".into())), Pred::Not(Box::new(leaf(Query::Regex("\\w{1000}{1000}".into()))))])).err().expect("refused");
        assert_eq!(leaf_of(&e).as_deref(), Some("1"));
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

/// Random TINQL text against the oracle, the per-row matcher and pruning.
mod tinql {
    use super::engine::{agree, bits, build_rows, Rng};
    use super::*;
    use bitbm25::oracle::Row;
    use bitbm25::{AllVisible, FieldSpec, PositionGaps, Pred, Schema, SchemaId, TinqlOptions, Weighting};

    const WORDS: [&str; 16] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t10", "t11", "the", "of", "wi-fi", "e-mail", "colour", "color", "x"];

    /// Rows of `WORDS` (skewed to the first), some NULL, empty or arrays of two.
    fn rows(seed: u64, n: usize, fields: usize) -> Vec<Row> {
        let mut r = Rng(seed | 1);
        let text = |r: &mut Rng| (0..1 + r.next(14)).map(|_| WORDS[(r.next(16) * r.next(16) / 15) as usize]).collect::<Vec<_>>().join(" ");
        (0..n as u64)
            .map(|i| {
                let texts = (0..fields)
                    .map(|_| match r.next(20) {
                        0 => None,
                        1 => Some(vec![String::new()]),
                        2..=5 => Some(vec![text(&mut r), text(&mut r)]),
                        _ => Some(vec![text(&mut r)]),
                    })
                    .collect();
                Row { id: i * 2 + 1, texts, values: vec![], excluded: i % 17 == 3 }
            })
            .collect()
    }

    fn term(r: &mut Rng) -> String {
        let w = |r: &mut Rng| WORDS[(r.next(16) * r.next(16) / 15) as usize].to_string();
        match r.next(24) {
            0 => format!("t{}*", r.next(2)),
            1 => "t?".into(),
            2 => "*1".into(),
            3 => format!("{}~1", w(r)),
            4 => "colour~0:2".into(),
            5 => format!("t{} TO t{}", r.next(3), 2 + r.next(5)),
            6 => "MATCHES t1.*".into(),
            7 => "e-mail*".into(),
            8 => format!("\"{} {}\"", w(r), w(r)),
            9 => format!("\"{} _ {}\"~{}", w(r), w(r), r.next(3)),
            10 => format!("\"{} [{} {}]\"", w(r), w(r), w(r)),
            11 => format!("[{} {}]", w(r), w(r)),
            12 => ",".into(),
            _ => w(r),
        }
    }

    fn text(r: &mut Rng, depth: u32) -> String {
        if depth == 0 || r.next(3) == 0 {
            return term(r);
        }
        let mut a = || text(r, depth - 1);
        let (x, y) = (a(), a());
        match r.next(16) {
            0 => format!("{x} {y}"),
            1 => format!("{x} OR {y}"),
            2 => format!("({x}) AND NOT ({y})"),
            3 => format!("({x}) NEAR/{} ({y})", r.next(4)),
            4 => format!("({x}) THEN/{} ({y})", r.next(4)),
            5 => format!("({x}) WITHIN {}", 1 + r.next(5)),
            6 => format!("({x}) ENCLOSES ({y})"),
            7 => format!("({x}) NOT ENCLOSED BY ({y})"),
            8 => format!("({x}) OVERLAPPING ({y})"),
            9 => format!("({x}) BEFORE ({y})"),
            10 => format!("({x}) IN FIRST {} WORDS", r.next(5)),
            11 => format!("({x}) IN LAST {}%", 25 * r.next(5)),
            12 => format!("({x}) IN MIDDLE 50%"),
            13 => format!("* NOT ENCLOSES ({y})"),
            14 => format!("({x}) IN WORDS {} TO {}", r.next(3), r.next(6)),
            _ => format!("* AND NOT ({y})"),
        }
    }

    #[test]
    fn random_tinql_equals_oracle() {
        for (config, gaps) in [("whitespace", PositionGaps::Collapse), ("standard stop=english", PositionGaps::Preserve), ("standard", PositionGaps::Collapse)] {
            let a: Analyzer = config.parse().unwrap();
            let mut f = FieldSpec::new(a.clone());
            (f.positions, f.gaps) = (true, gaps);
            let s = Schema::new(SchemaId { base: 12, paths: 0 }, vec![f.clone(), f], vec![]);
            let all = rows(7, 2_400, 2);
            let parts: Vec<Part> = all.chunks(800).map(|c| build_rows(&s, c)).collect();
            let mut r = Rng(0xA076_1D64_78BD_642F);
            let (mut tried, mut matched) = (0, 0);
            for _ in 0..300 {
                let t = text(&mut r, 3);
                let q = match Query::parse_tin_field(&a, gaps, &t, &TinqlOptions::default()) {
                    Ok(q) => q,
                    Err(e) if id(&e) == "tinql-match-all-in-span" => continue, // `*` nested in a span
                    Err(e) => panic!("{t}: {e}"),
                };
                let p = Pred::Leaf { field: (tried % 2) as u16, query: q, weight: Weighting::Bm25 };
                tried += 1;
                matched += (agree(&parts, &s, &all, &p) > 0) as usize;
            }
            assert!(matched > 100, "{config}: only {matched} of {tried} matched");
        }
    }

    fn one_field(gaps: PositionGaps, texts: &[&[&str]]) -> (Schema, Vec<Row>, Vec<Part>) {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        (f.positions, f.gaps) = (true, gaps);
        let s = Schema::new(SchemaId { base: 13, paths: 0 }, vec![f], vec![]);
        let rows: Vec<Row> = texts.iter().enumerate().map(|(i, t)| Row { id: i as u64, texts: vec![Some(t.iter().map(|s| s.to_string()).collect())], values: vec![], excluded: false }).collect();
        let parts = vec![build_rows(&s, &rows)];
        (s, rows, parts)
    }

    fn ids(parts: &[Part], gaps: PositionGaps, text: &str) -> Vec<u64> {
        let q = Query::parse_tin_field(&Analyzer::whitespace(), gaps, text, &TinqlOptions::default()).unwrap();
        let mut got: Vec<u64> = Search::new(parts.to_vec(), q).unwrap().top_k(100).unwrap().into_iter().map(|h| h.0).collect();
        got.sort();
        got
    }

    #[test]
    fn preserve_and_arrays_agree() {
        let texts: &[&[&str]] = &[&["a b", "c t1"], &["t1 x", "y"], &["x t1 y z"], &["t1"]];
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            let (s, rows, parts) = one_field(gaps, texts);
            for t in ["t1 IN LAST 2 WORDS", "t1 IN MIDDLE 50%", "* NOT ENCLOSES t1", "* NOT ENCLOSES z", "\"b c\"", "b NEAR/0 c", "t1 IN FIRST 2 WORDS"] {
                let q = Query::parse_tin_field(&Analyzer::whitespace(), gaps, t, &TinqlOptions::default()).unwrap();
                agree(&parts, &s, &rows, &Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 });
            }
        }
        // across elements: collapse joins them, preserve keeps 100 positions between
        let (_, _, c) = one_field(PositionGaps::Collapse, texts);
        let (_, _, p) = one_field(PositionGaps::Preserve, texts);
        assert_eq!(ids(&c, PositionGaps::Collapse, "\"b c\""), [0]);
        assert_eq!(ids(&p, PositionGaps::Preserve, "\"b c\""), Vec::<u64>::new());
        // `*` covers both elements under preserve: every row but the one holding z
        assert_eq!(ids(&p, PositionGaps::Preserve, "* NOT ENCLOSES z"), [0, 1, 3]);
        // IN LAST reads the term count: under preserve row 0's t1 sits at 101, past len 4
        assert_eq!(ids(&c, PositionGaps::Collapse, "t1 IN LAST 1 WORDS"), [0, 3]);
        assert_eq!(ids(&p, PositionGaps::Preserve, "t1 IN LAST 1 WORDS"), [3]);
        // `*`'s interval is the row's extent: [0, 1] on the string `t1 t2`, past position 100 on
        // the array ["t1", "t2"] under preserve, which no first-2-words window holds
        let (s2, rows2, p2) = one_field(PositionGaps::Preserve, &[&["t1 t2"], &["t1", "t2"]]);
        assert_eq!(ids(&p2, PositionGaps::Preserve, "(* ENCLOSES t1) IN FIRST 2 WORDS"), [0]);
        let q = Query::parse_tin_field(&Analyzer::whitespace(), PositionGaps::Preserve, "(* ENCLOSES t1) IN FIRST 2 WORDS", &TinqlOptions::default()).unwrap();
        agree(&p2, &s2, &rows2, &Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 });
    }

    /// The Lead manifest's equivalent for `(* ENCLOSES t1) IN FIRST 2 WORDS` on strings.
    #[test]
    fn whole_row_equivalent() {
        let texts: Vec<String> = (0..400).map(|i| (0..1 + i % 4).map(|j| format!("t{}", (i * 7 + j * 3) % 3)).collect::<Vec<_>>().join(" ")).collect();
        let owned: Vec<Vec<&str>> = texts.iter().map(|t| vec![t.as_str()]).collect();
        let refs: Vec<&[&str]> = owned.iter().map(|v| v.as_slice()).collect();
        let (_, _, parts) = one_field(PositionGaps::Collapse, &refs);
        let a = ids(&parts, PositionGaps::Collapse, "(* ENCLOSES t1) IN FIRST 2 WORDS");
        assert!(!a.is_empty());
        assert_eq!(a, ids(&parts, PositionGaps::Collapse, "t1 AND NOT ((MATCHES .*) IN WORDS 3 TO 3)"));
    }

    #[test]
    fn scoring_rules() {
        let (_, _, parts) = one_field(PositionGaps::Collapse, &[&["apple pie apple"], &["apple pie"], &["colour x"], &["color x"], &["appx"]]);
        let score = |t: &str| -> Vec<(u64, f32)> {
            let q = Query::parse_tin_field(&Analyzer::whitespace(), PositionGaps::Collapse, t, &TinqlOptions::default()).unwrap();
            let mut h = Search::new(parts.clone(), q).unwrap().top_k(10).unwrap();
            h.sort_by_key(|x| x.0);
            h
        };
        // fuzzy: the literal scores where present; an edit-only match scores nothing
        let f = score("colour~1");
        assert!(f.len() == 2 && f[0].1 > 0.0 && f[1].1 == 0.0, "{f:?}");
        // patterns and ranges score nothing
        assert!(score("app*").iter().all(|h| h.1 == 0.0) && score("apple TO appz").iter().all(|h| h.1 == 0.0));
        // both sides of a negated relation's positive side score, the excluded side doesn't
        let both = score("(apple NEAR/5 pie) NOT ENCLOSES apple");
        let plain = score("apple pie");
        assert_eq!(bits(&both), bits(&plain.iter().copied().filter(|h| both.iter().any(|b| b.0 == h.0)).collect::<Vec<_>>()));
        assert_eq!(bits(&score("x AND NOT appx")), bits(&score("x")));
    }

    #[test]
    fn adjacent_equals_gaps_zero() {
        let s = super::engine::schema(1, PositionGaps::Collapse, true);
        let rows = oracle::random_rows(31, &s, 2_000);
        let parts = vec![build_rows(&s, &rows)];
        let mut r = Rng(77);
        for _ in 0..200 {
            let words: Vec<String> = (0..2 + r.next(3)).map(|_| format!("t{}", r.next(6))).collect();
            let phrase = Query::Phrase(words.clone());
            let span = Query::Span(Box::new(bitbm25::Span::Gaps { lo: 0, hi: 0, inner: Box::new(bitbm25::Span::Ordered(words.iter().map(|w| bitbm25::Span::Slot(Query::Term(w.clone()))).collect())) }));
            let a = Search::new(parts.clone(), phrase).unwrap();
            let b = Search::new(parts.clone(), span).unwrap();
            assert_eq!(bits(&a.top_k(20).unwrap()), bits(&b.top_k(20).unwrap()), "{words:?}");
            assert_eq!(a.count(&mut AllVisible).unwrap(), b.count(&mut AllVisible).unwrap(), "{words:?}");
        }
    }
}

/// Second plan review (Claude): limits counted before anything compiles, linear grouping of
/// structurally equal children, groups decided before expansion, unscored queries on every path.
mod review {
    use super::engine::{agree, build_rows};
    use super::*;
    use bitbm25::oracle::Row;
    use bitbm25::{FieldSpec, PositionGaps, Pred, Schema, SchemaId, TinqlOptions, Weighting};
    use std::time::Instant;

    fn tin(text: &str) -> std::io::Result<Query> {
        Query::parse_tin_field(&Analyzer::whitespace(), PositionGaps::Collapse, text, &TinqlOptions::default())
    }

    #[test]
    fn patterns_counted_before_compiling() {
        let t0 = Instant::now();
        let e = tin(&"MATCHES \\w{40} ".repeat(60_000)).err().expect("refused");
        assert_eq!(id(&e), "query-too-many-patterns");
        let e = tin(&"a?b ".repeat(100_000)).err().expect("refused");
        assert_eq!(id(&e), "query-too-many-patterns");
        // a hand-built query: `check` counts first
        let many = Query::Or((0..65_000).map(|_| Query::Regex("\\w{40}".into())).collect());
        assert_eq!(id(&many.check().err().expect("refused")), "query-too-many-patterns");
        assert!(t0.elapsed().as_secs_f64() < 5.0, "{:?}", t0.elapsed());
        assert!(tin(&"MATCHES a ".repeat(64)).is_ok());
    }

    #[test]
    fn wide_unordered_is_linear() {
        // past the cap on span nodes: refused at once
        let words: Vec<String> = (0..130_000).map(|i| format!("w{i}")).collect();
        let t0 = Instant::now();
        assert_eq!(id(&tin(&format!("({}) NEAR/1 x", words.join(" "))).err().expect("refused")), "query-too-many-terms");
        // under it: grouping, compiling and matching a row holding every word stay linear
        let q = tin(&format!("({}) NEAR/1 x", words[..10_000].join(" "))).unwrap();
        let m = q.matcher().unwrap();
        let row = format!("{} x", words[..10_000].join(" "));
        for _ in 0..3 {
            assert!(m.matches(&Analyzer::whitespace(), &row).unwrap());
        }
        assert!(t0.elapsed().as_secs_f64() < 10.0, "{:?}", t0.elapsed());
    }

    /// A plan of many terms (expansions) counts through the windowed tree scan: the same rows as
    /// the oracle, with exclusions, over several segments.
    #[test]
    fn many_terms_window_by_window() {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        let s = Schema::new(SchemaId { base: 15, paths: 0 }, vec![f], vec![]);
        let mut r = super::engine::Rng(99);
        let all: Vec<Row> = (0..5_000u64)
            .map(|i| {
                let text = (0..1 + r.next(12)).map(|_| format!("w{:03}", r.next(300))).collect::<Vec<_>>().join(" ");
                Row { id: i * 3, texts: vec![Some(vec![text])], values: vec![], excluded: i % 13 == 5 }
            })
            .collect();
        let parts: Vec<Part> = all.chunks(2_000).map(|c| build_rows(&s, c)).collect();
        for text in ["w1* w2*", "w1* NEAR/3 w2*", "(w0* OR w2*) AND NOT w11*", "w1* THEN/0 w2* IN FIRST 4 WORDS"] {
            let q = tin(text).unwrap();
            assert!(agree(&parts, &s, &all, &Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 }) > 10, "{text}");
        }
    }

    /// Many different patterns (up to the 64 a query may hold) that all expand alike: regrouping
    /// is one pass, and the index agrees with the matcher.
    #[test]
    fn colliding_children_regroup_in_one_pass() {
        let (s, all, parts) = rows(&["abc", "abc abc", "x"]);
        let pre = |p: String| bitbm25::Span::Slot(Query::Unscored { inner: Box::new(Query::Prefix(p)), src: None });
        let kids: Vec<bitbm25::Span> = (0..63).map(|i| if i % 2 == 0 { pre("a".into()) } else { bitbm25::Span::Or(vec![pre("ab".into())]) }).chain([pre("abc".into())]).collect();
        let q = Query::Span(Box::new(bitbm25::Span::Unordered(kids)));
        let t0 = Instant::now();
        agree(&parts, &s, &all, &Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 });
        assert!(t0.elapsed().as_secs_f64() < 10.0, "{:?}", t0.elapsed());
    }

    fn rows(texts: &[&str]) -> (Schema, Vec<Row>, Vec<Part>) {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        f.positions = true;
        let s = Schema::new(SchemaId { base: 14, paths: 0 }, vec![f], vec![]);
        let rows: Vec<Row> = texts.iter().enumerate().map(|(i, t)| Row { id: i as u64, texts: vec![Some(vec![t.to_string()])], values: vec![], excluded: false }).collect();
        let parts = vec![build_rows(&s, &rows)];
        (s, rows, parts)
    }

    #[test]
    fn equal_children_by_shape_before_expansion() {
        let (s, all, parts) = rows(&["t1x", "t1x t1y", "abc", "abc abd", "abd x"]);
        let ids = |text: &str| -> Vec<u64> {
            let q = tin(text).unwrap();
            let p = Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 };
            agree(&parts, &s, &all, &p);
            let mut v: Vec<u64> = Search::new(parts.clone(), p).unwrap().top_k(10).unwrap().into_iter().map(|h| h.0).collect();
            v.sort();
            v
        };
        // two equal patterns take two distinct occurrences, whatever their sources in the text
        assert_eq!(ids("(t1* AND t1*) WITHIN 5"), [1]);
        assert_eq!(ids("(t1x AND t1x) WITHIN 5"), Vec::<u64>::new());
        // different patterns that expand alike may share one occurrence, in the index as in the matcher
        assert_eq!(ids("(ab* AND abc*) WITHIN 5"), [2, 3]);
        assert_eq!(ids("(ab* AND abc*) NEAR/5 x"), Vec::<u64>::new());
        // hand-built: a wrap that keeps two groups apart must not merge one with a third
        let pre = |p: &str| bitbm25::Span::Slot(Query::Unscored { inner: Box::new(Query::Prefix(p.into())), src: None });
        let q = Query::Span(Box::new(bitbm25::Span::Unordered(vec![pre("a"), pre("ab"), bitbm25::Span::Or(vec![pre("a")])])));
        assert!(agree(&parts, &s, &all, &Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 }) > 0);
    }
}
