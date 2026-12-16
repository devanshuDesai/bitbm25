//! Piece 3, query shape (`docs/superpowers/specs/2026-12-04-query-shape-design.md`): `AT LEAST`,
//! boosts and constants in TINQL, the composed block test and per-leaf score contributions,
//! through the public API.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use bitbm25::oracle::{self, Row};
use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Part, PositionGaps, Pred, Query, Schema, SchemaId, Search, Span, Value, Weighting};

fn schema(fields: usize, positions: bool) -> Schema {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    (f.positions, f.gaps) = (positions, PositionGaps::Collapse);
    Schema::new(SchemaId { base: 11, paths: 0 }, vec![f; fields], vec![])
}

/// A segment of `rows` under `s`, its excluded rows left out.
fn build_rows(s: &Schema, rows: &[Row]) -> Part {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let mut b = Builder::new(o).unwrap();
    for r in rows {
        let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
        let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
        b.add_row(r.id, &texts, &r.values).unwrap();
    }
    let seg = b.finish().unwrap();
    let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
    Part::new(seg, Some(ex))
}

fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
    h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
}

fn id(e: &std::io::Error) -> &'static str {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) => id,
        _ => "",
    }
}

/// The engine agrees with the oracle on `p`: ranking, pruned = exhaustive bit for bit, count
/// and the matching ids. Returns the matching ids.
fn agree(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred) -> BTreeSet<u64> {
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
    ids
}

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

fn t(s: &str) -> Query {
    Query::Term(s.into())
}

fn at_least(min: u32, kids: Vec<Query>) -> Query {
    Query::AtLeast { min, kids }
}

fn leaf(q: Query) -> Pred {
    Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 }
}

/// Rows of one text field: `Some(text)` or NULL.
fn rows_of(texts: &[Option<&str>]) -> Vec<Row> {
    texts.iter().enumerate().map(|(i, x)| Row { id: i as u64, texts: vec![x.map(|x| vec![x.to_string()])], values: vec![], excluded: false }).collect()
}

#[test]
fn at_least_matches_as_counting() {
    let s = schema(1, true);
    let rows = rows_of(&[Some("a b"), Some("a"), Some("c"), Some(""), Some("b c d"), None]);
    let parts = vec![build_rows(&s, &rows)];
    let set = |ids: &[u64]| ids.iter().copied().collect::<BTreeSet<u64>>();
    assert_eq!(agree(&parts, &s, &rows, &leaf(at_least(2, vec![t("a"), t("b"), t("c")]))), set(&[0, 4]));
    let or = agree(&parts, &s, &rows, &leaf(Query::Or(vec![t("a"), t("b")])));
    assert_eq!(agree(&parts, &s, &rows, &leaf(at_least(1, vec![t("a"), t("b")]))), or);
    assert_eq!(agree(&parts, &s, &rows, &leaf(at_least(0, vec![t("a"), t("z")]))), set(&[0, 1, 2, 4]));
    assert_eq!(agree(&parts, &s, &rows, &leaf(at_least(4, vec![t("a"), t("b"), t("c")]))), set(&[]));
    assert_eq!(agree(&parts, &s, &rows, &leaf(at_least(2, vec![t("a"), t("a"), t("c")]))), set(&[0, 1]));
    // row 0 scores as the OR of the kids: every positive term of every kid
    let score = |q: Query| {
        let hits = Search::new(parts.clone(), leaf(q)).unwrap().top_k(10).unwrap();
        hits.iter().find(|h| h.0 == 0).unwrap().1.to_bits()
    };
    assert_eq!(score(at_least(2, vec![t("a"), t("b"), t("c")])), score(Query::Or(vec![t("a"), t("b"), t("c")])));
}

/// A random leaf query holding `AtLeast` nodes: nested under And, Or and Not beside a positive
/// kid, kids holding phrases, `Unscored(AnyTerm)` and nested `AtLeast`s, `min` 0..=len+1.
fn at_least_query(r: &mut Rng, depth: u32) -> Query {
    let word = |r: &mut Rng| t(&format!("t{}", r.next(12)));
    if depth == 0 || r.next(4) == 0 {
        return match r.next(7) {
            0 => Query::Phrase(vec![format!("t{}", r.next(6)), format!("t{}", r.next(6))]),
            1 => Query::Unscored { inner: Box::new(Query::AnyTerm), src: None },
            _ => word(r),
        };
    }
    let kids = |r: &mut Rng| (0..1 + r.next(4)).map(|_| at_least_query(r, depth - 1)).collect::<Vec<_>>();
    match r.next(5) {
        0 => Query::And(vec![at_least_query(r, depth - 1), Query::Not(Box::new(at_least_query(r, depth - 1)))]),
        1 => Query::Or(kids(r)),
        2 => Query::And(kids(r)),
        _ => {
            let kids = kids(r);
            let min = r.next(kids.len() as u64 + 2) as u32;
            at_least(min, kids)
        }
    }
}

#[test]
fn at_least_hand_built_random_equals_oracle() {
    let s = schema(1, true);
    let rows = oracle::random_rows(11, &s, 3_000);
    let parts = vec![build_rows(&s, &rows)];
    let mut r = Rng(11);
    let (mut matched, mut with) = (0, 0);
    for _ in 0..2_000 {
        let q = at_least(r.next(3) as u32, vec![at_least_query(&mut r, 3), at_least_query(&mut r, 3), at_least_query(&mut r, 2)]);
        let q = match r.next(3) {
            0 => Query::And(vec![word_or(&mut r), Query::Not(Box::new(q))]),
            1 => Query::Or(vec![word_or(&mut r), q]),
            _ => q,
        };
        if q.check().is_err() {
            continue;
        }
        with += 1;
        matched += !agree(&parts, &s, &rows, &leaf(q)).is_empty() as usize;
    }
    assert!(with > 1_500 && matched > 500, "{with} checked, {matched} matched");
}

fn word_or(r: &mut Rng) -> Query {
    Query::Or(vec![t(&format!("t{}", r.next(10))), t(&format!("t{}", r.next(10)))])
}

#[test]
fn at_least_checks() {
    let e = at_least(1, vec![Query::Not(Box::new(t("a")))]).check().unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("NOT must sit in an AND with a positive term"), "{e}");
    let e = at_least(1, vec![Query::All]).check().unwrap_err();
    assert!(e.to_string().contains("may only be a leaf's whole query"), "{e}");
    let mut q = t("a");
    for _ in 0..65 {
        q = at_least(1, vec![q]);
    }
    assert_eq!(id(&q.check().unwrap_err()), "query-too-deep");
}
/// The engine agrees with the oracle on `p` through `cursor()` too (every row, in order).
fn agree_cursor(parts: &[Part], s: &Schema, rows: &[Row], p: &Pred) {
    let want = oracle::search(rows, s, p, &[]);
    let got: Vec<(u64, f32)> = Search::new(parts.to_vec(), p.clone()).unwrap().cursor().map(Result::unwrap).collect();
    oracle::check_ranking(&got, &want, want.len()).unwrap_or_else(|e| panic!("{p:?} cursor: {e}"));
    assert_eq!(got.len(), want.len(), "{p:?}");
}

/// A random `Pred` holding `AtLeast` leaves under `Or`, `DisMax` and `Not`, with
/// `Unscored(AnyTerm)` and `AtLeast{0, ..}` kids, beside filters on column 0.
fn msm_pred(r: &mut Rng, depth: u32) -> Pred {
    let word = |r: &mut Rng| t(&format!("t{}", r.next(10)));
    let kid = |r: &mut Rng| match r.next(8) {
        0 => Query::Unscored { inner: Box::new(Query::AnyTerm), src: None },
        1 => at_least(0, vec![word(r), word(r)]),
        2 => Query::Phrase(vec![format!("t{}", r.next(4)), format!("t{}", r.next(4))]),
        _ => word(r),
    };
    if depth == 0 || r.next(3) == 0 {
        return match r.next(5) {
            0 => Pred::Filter(Filter::Cmp { col: 0, op: [CmpOp::Lt, CmpOp::Ge, CmpOp::Eq][r.next(3) as usize], value: Value::Int(r.next(10) as i64) }),
            1 => leaf(word(r)),
            _ => {
                let kids: Vec<Query> = (0..2 + r.next(4)).map(|_| kid(r)).collect();
                let min = r.next(kids.len() as u64 + 2) as u32;
                leaf(at_least(min, kids))
            }
        };
    }
    let kids = |r: &mut Rng| (0..2 + r.next(2)).map(|_| msm_pred(r, depth - 1)).collect::<Vec<_>>();
    match r.next(5) {
        0 => Pred::And(kids(r)),
        1 | 2 => Pred::Or(kids(r)),
        3 => Pred::DisMax(kids(r)),
        _ => Pred::And(vec![msm_pred(r, depth - 1), Pred::Not(Box::new(msm_pred(r, depth - 1)))]),
    }
}

/// 20,000 rows in blocks of 64: a fifth of the blocks hold one term only (`t<b % 7>`), the rest
/// words of t0..t9 with NULL and empty rows; column 0 an int in 0..10.
fn block_rows(s: &Schema) -> Vec<Row> {
    let mut r = Rng(0x9E37_79B9);
    (0..20_000u64)
        .map(|i| {
            let b = i / 64;
            let text = match (b % 5, r.next(20)) {
                (0, _) => Some(vec![format!("t{}", b % 7)]),
                (_, 0) => None,
                (_, 1) => Some(vec![String::new()]),
                _ => Some(vec![(0..1 + r.next(6)).map(|_| format!("t{}", r.next(10))).collect::<Vec<_>>().join(" ")]),
            };
            let values = vec![if r.next(10) == 0 { Value::Null } else { Value::Int(r.next(10) as i64) }];
            Row { id: i, texts: vec![text].into_iter().take(s.fields.len()).collect(), values, excluded: false }
        })
        .collect()
}

#[test]
fn may_match_never_skips_a_match() {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    (f.positions, f.gaps) = (true, PositionGaps::Collapse);
    let s = Schema::new(SchemaId { base: 12, paths: 0 }, vec![f], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    let rows = block_rows(&s);
    let parts = vec![build_rows(&s, &rows)];
    let mut r = Rng(13);
    let mut matched = 0;
    for i in 0..2_000 {
        let p = msm_pred(&mut r, 3);
        if Search::new(parts.clone(), p.clone()).is_err() {
            continue; // a bare NOT and the like
        }
        matched += !agree(&parts, &s, &rows, &p).is_empty() as usize;
        if i % 10 == 0 {
            agree_cursor(&parts, &s, &rows, &p);
        }
    }
    assert!(matched > 800, "only {matched} matched");
    // block 3 holds only `d`: its rows come back under an OR with an AT LEAST that can't match there
    let texts: Vec<Option<&str>> = (0..64 * 6).map(|i| Some(if i / 64 == 3 { "d" } else { ["a b", "c", "a c x", "x"][i % 4] })).collect();
    let s1 = schema(1, true);
    let rows = rows_of(&texts);
    let parts = vec![build_rows(&s1, &rows)];
    let p = leaf(Query::Or(vec![at_least(2, vec![t("a"), t("b"), t("c")]), t("d")]));
    let ids = agree(&parts, &s1, &rows, &p);
    assert!((192..256).all(|i| ids.contains(&i)), "block 3's rows");
    agree_cursor(&parts, &s1, &rows, &p);
}

/// A span slot's query: a term (skewed low), an unscored pattern, or a fuzzy literal.
fn slot(r: &mut Rng) -> Query {
    let w = |r: &mut Rng| format!("t{}", r.next(12));
    let unscored = |q: Query| Query::Unscored { inner: Box::new(q), src: None };
    match r.next(10) {
        0 => unscored(Query::Prefix(format!("t{}", 1 + r.next(3)))),
        1 => {
            let lit = w(r);
            Query::Or(vec![Query::Term(lit.clone()), unscored(Query::Fuzzy { term: lit, distance: 1, prefix: 1, transpositions: false })])
        }
        _ => Query::Term(w(r)),
    }
}

/// A random span: NEAR, THEN, phrases with slots, relations, WITHIN and IN.
fn span(r: &mut Rng, depth: u32) -> Span {
    use bitbm25::PosFilter;
    use Span::*;
    if depth == 0 || r.next(3) == 0 {
        return match r.next(10) {
            0 => AllAt(vec![slot(r), slot(r)]),
            _ => Slot(slot(r)),
        };
    }
    let b = |r: &mut Rng| Box::new(span(r, depth - 1));
    let kids = |r: &mut Rng| (0..1 + r.next(3)).map(|_| span(r, depth - 1)).collect::<Vec<_>>();
    let n = r.next(5) as u32;
    match r.next(10) {
        0 => Or(kids(r)),
        1 | 2 => Gaps { lo: 0, hi: n, inner: Box::new(if r.next(2) == 0 { Ordered(kids(r)) } else { Unordered(kids(r)) }) },
        3 => Gaps { lo: 0, hi: 0, inner: Box::new(Ordered(kids(r))) },
        4 => MaxWidth(1 + n, b(r)),
        5 => Window(PosFilter::FirstWords(n + 1), b(r)),
        6 => Containing(b(r), b(r)),
        7 => NotContaining(b(r), b(r)),
        8 => Before(b(r), b(r)),
        _ => Unordered(kids(r)),
    }
}

/// `s` with each slot's query (and `AllAt` member) boosted by one of `factors`, at random.
fn boosted(s: &Span, r: &mut Rng) -> Span {
    use Span::*;
    let q = |q: &Query, r: &mut Rng| match r.next(2) {
        0 => q.clone(),
        _ => Query::Boost(Box::new(q.clone()), [2.0, 0.0, -1.5, 1e-7][r.next(4) as usize]),
    };
    let b = |k: &Span, r: &mut Rng| Box::new(boosted(k, r));
    let all = |ks: &[Span], r: &mut Rng| ks.iter().map(|k| boosted(k, r)).collect::<Vec<_>>();
    match s {
        Slot(x) => Slot(q(x, r)),
        AllAt(xs) => AllAt(xs.iter().map(|x| q(x, r)).collect()),
        Whole => Whole,
        Empty => Empty,
        Or(ks) => Or(all(ks, r)),
        Ordered(ks) => Ordered(all(ks, r)),
        Unordered(ks) => Unordered(all(ks, r)),
        Gaps { lo, hi, inner } => Gaps { lo: *lo, hi: *hi, inner: b(inner, r) },
        MaxWidth(n, k) => MaxWidth(*n, b(k, r)),
        Window(f, k) => Window(*f, b(k, r)),
        Containing(x, y) => Containing(b(x, r), b(y, r)),
        ContainedBy(x, y) => ContainedBy(b(x, r), b(y, r)),
        NotContaining(x, y) => NotContaining(b(x, r), b(y, r)),
        NotContainedBy(x, y) => NotContainedBy(b(x, r), b(y, r)),
        Overlapping(x, y) => Overlapping(b(x, r), b(y, r)),
        NonOverlapping(x, y) => NonOverlapping(b(x, r), b(y, r)),
        Before(x, y) => Before(b(x, r), b(y, r)),
        After(x, y) => After(b(x, r), b(y, r)),
        _ => unreachable!("every span variant is above"),
    }
}

/// The rows a leaf of `q` matches by the index, by the `Matcher` row by row, and by the oracle.
fn three_ways(parts: &[Part], s: &Schema, rows: &[Row], q: &Query) -> [BTreeSet<u64>; 3] {
    let p = leaf(q.clone());
    let mut index = BTreeSet::new();
    Search::new(parts.to_vec(), p.clone())
        .unwrap_or_else(|e| panic!("{q:?}: {e}"))
        .for_each(|id| {
            index.insert(id);
            ControlFlow::Continue(())
        })
        .unwrap();
    let m = q.matcher().unwrap();
    let f = &s.fields[0];
    let matcher = rows
        .iter()
        .filter(|r| !r.excluded)
        .filter(|r| r.texts[0].as_ref().is_some_and(|t| m.matches_value(&f.analyzer, f.gaps, bitbm25::TextValue::Many(&t.iter().map(String::as_str).collect::<Vec<_>>())).unwrap()))
        .map(|r| r.id)
        .collect();
    let oracle = oracle::search(rows, s, &p, &[]).into_iter().map(|h| h.0).collect();
    [index, matcher, oracle]
}

#[test]
fn boost_in_slot_matches_as_unboosted() {
    let s = schema(1, true);
    let rows = oracle::random_rows(17, &s, 2_000);
    let parts = vec![build_rows(&s, &rows)];
    let mut r = Rng(17);
    let (mut tried, mut matched) = (0, 0);
    for _ in 0..500 {
        let depth = 1 + r.next(3) as u32;
        let sp = span(&mut r, depth);
        let plain = Query::Span(Box::new(sp.clone()));
        if plain.check().is_err() {
            continue;
        }
        tried += 1;
        let want = three_ways(&parts, &s, &rows, &plain);
        assert!(want[0] == want[1] && want[1] == want[2], "{plain:?}");
        let b = Query::Span(Box::new(boosted(&sp, &mut r)));
        assert_eq!(three_ways(&parts, &s, &rows, &b), want, "{b:?}");
        matched += !want[0].is_empty() as usize;
    }
    assert!(tried > 400 && matched > 150, "{tried} tried, {matched} matched");
}

#[test]
fn boosted_repeats_group_as_written() {
    let s = schema(1, true);
    let rows = rows_of(&[Some("a a"), Some("a"), Some("a x x a"), Some("x a a y")]);
    let parts = vec![build_rows(&s, &rows)];
    let two = |first: Query| Query::Span(Box::new(Span::MaxWidth(2, Box::new(Span::Unordered(vec![Span::Slot(first), Span::Slot(t("a"))])))));
    let want = three_ways(&parts, &s, &rows, &two(t("a")));
    assert_eq!(want[0], BTreeSet::from([0, 3]));
    for first in [Query::Boost(Box::new(t("a")), 2.0), Query::Unscored { inner: Box::new(t("a")), src: Some(0..1) }] {
        let got = three_ways(&parts, &s, &rows, &two(first.clone()));
        assert_eq!(got, [want[0].clone(), want[0].clone(), want[0].clone()], "{first:?}");
    }
}

/// The oracle's walk over `p` from a row's leaf values and contributions (leaves numbered
/// depth-first): each TRUE leaf's contributions added in order to one `f64`; a dis-max adds the
/// best of its children holding a TRUE leaf, each accumulated apart. Returns whether a leaf
/// under `p` is TRUE.
fn replay(p: &Pred, leaves: &[bitbm25::Truth], contribs: &[Vec<f64>], next: &mut usize, acc: &mut f64) -> bool {
    match p {
        Pred::Leaf { .. } => {
            let i = *next;
            *next += 1;
            let on = leaves[i] == bitbm25::Truth::True;
            if on {
                contribs[i].iter().for_each(|c| *acc += c);
            }
            on
        }
        Pred::And(v) | Pred::Or(v) => v.iter().fold(false, |any, k| replay(k, leaves, contribs, next, acc) | any),
        Pred::Not(k) => replay(k, leaves, contribs, next, acc),
        Pred::DisMax(v) => {
            let mut best: Option<f64> = None;
            for k in v {
                let mut a = 0.0;
                if replay(k, leaves, contribs, next, &mut a) {
                    best = Some(best.map_or(a, |b: f64| b.max(a)));
                }
            }
            if let Some(b) = best {
                *acc += b;
            }
            best.is_some()
        }
        _ => false,
    }
}

/// `p` with its boosts swapped for the contribution tests' factors (1e30 → 3e7, and 0.5 → 1e-7
/// on odd seeds), so both the folded and the unfolded weights are exercised.
fn reweighed(p: Pred, odd: bool) -> Pred {
    match p {
        Pred::Leaf { field, query: Query::Boost(q, w), weight } => {
            let w = if w == 1e30 { 3e7 } else if w == 0.5 && odd { 1e-7 } else { w };
            Pred::Leaf { field, query: Query::Boost(q, w), weight }
        }
        Pred::And(v) => Pred::And(v.into_iter().map(|p| reweighed(p, odd)).collect()),
        Pred::Or(v) => Pred::Or(v.into_iter().map(|p| reweighed(p, odd)).collect()),
        Pred::DisMax(v) => Pred::DisMax(v.into_iter().map(|p| reweighed(p, odd)).collect()),
        Pred::Not(k) => Pred::Not(Box::new(reweighed(*k, odd))),
        p => p,
    }
}

#[test]
fn contributions_replay_to_the_score() {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    (f.positions, f.gaps) = (true, PositionGaps::Collapse);
    let s = std::sync::Arc::new(Schema::new(SchemaId { base: 13, paths: 0 }, vec![f.clone(), f], vec![ColumnSpec::new(ColumnKind::Int, false)]));
    let rows = oracle::random_rows(23, &s, 3_000);
    let parts = vec![build_rows(&s, &rows)];
    let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
    let (mut tried, mut rows_seen) = (0, 0);
    for seed in 0..1_000u64 {
        let p = reweighed(oracle::random_pred(seed, &s, &vocab), seed % 2 == 1);
        let Ok(search) = Search::in_schema(s.clone(), parts.clone(), p.clone()) else { continue };
        tried += 1;
        for keys in [vec![bitbm25::SortKey::Score], vec![bitbm25::SortKey::Column { col: 0, desc: false, nulls_first: false }]] {
            let mut cur = search.clone().with_contributions().order(keys.clone()).unwrap().cursor();
            let mut plain = search.clone().order(keys.clone()).unwrap().cursor();
            while let Some(hit) = cur.next() {
                let (id, score) = hit.unwrap();
                let (pid, pscore) = plain.next().expect("as many rows").unwrap();
                assert_eq!((id, score.to_bits()), (pid, pscore.to_bits()), "{p:?} {keys:?}: with and without contributions");
                assert!(plain.contributions().is_empty(), "off by default");
                let (mut next, mut acc) = (0, 0.0);
                replay(&p, cur.leaves(), cur.contributions(), &mut next, &mut acc);
                assert_eq!(cur.contributions().len(), next, "{p:?}: one Vec per leaf");
                assert_eq!((acc as f32).to_bits(), score.to_bits(), "{p:?} {keys:?} row {id}: replayed {acc} vs {score}");
                rows_seen += 1;
            }
            assert!(plain.next().is_none(), "{p:?} {keys:?}: as many rows");
        }
    }
    assert!(tried > 800 && rows_seen > 50_000, "{tried} searches, {rows_seen} rows");
}

#[test]
fn contributions_of_constant_and_untrue() {
    let s = schema(1, true);
    let rows = rows_of(&[Some("a"), Some("b c")]);
    let parts = vec![build_rows(&s, &rows)];
    let p = Pred::Or(vec![Pred::Leaf { field: 0, query: t("a"), weight: Weighting::Constant(2.5) }, leaf(t("b"))]);
    let mut cur = Search::new(parts, p).unwrap().with_contributions().cursor();
    let mut seen = 0;
    while let Some(hit) = cur.next() {
        if hit.unwrap().0 == 0 {
            assert_eq!(cur.contributions(), &[vec![2.5], vec![]]);
            seen += 1;
        }
    }
    assert_eq!(seen, 1);
}

// ---------------------------------------------------------------------------------------------
// Task 8: conformance against the oracle and Lead's weight walk

/// A TINQL syntax tree for the conformance tests: printed to text (`print`), and walked as Lead
/// walks the written query (`lead_walk`), independent of lowering.
#[derive(Clone, Debug)]
enum Gen {
    Word(String),
    Fuzzy(String),
    Pattern(String),
    Star,
    /// words, an optional slot of words after them, slop
    Phrase(Vec<String>, Option<Vec<Gen>>, Option<u32>),
    Boost(Box<Gen>, f32),
    And(Vec<Gen>),
    Or(Vec<Gen>),
    List(Vec<Gen>),
    AndNot(Box<Gen>, Box<Gen>),
    Near(Box<Gen>, Box<Gen>, u32, bool),
    Rel(Box<Gen>, Box<Gen>, bool),
    Within(Box<Gen>, u32),
    AtLeast(u32, bool, Vec<Gen>),
}

const FACTORS: [f32; 7] = [2.0, 0.5, -1.0, 0.0, 3.0, 1.5, -0.25];

/// A random tree; `span`: an operand of a positional construct (no `*` there).
fn gen(r: &mut Rng, depth: u32, span: bool) -> Gen {
    let w = |r: &mut Rng| format!("t{}", r.next(21));
    if depth == 0 || r.next(4) == 0 {
        return match r.next(12) {
            0 => Gen::Fuzzy(w(r)),
            1 => Gen::Pattern(format!("t{}", 1 + r.next(2))),
            2 if !span => Gen::Star,
            3 => {
                let words = (0..1 + r.next(2)).map(|_| w(r)).collect();
                let slot = (r.next(3) == 0).then(|| (0..1 + r.next(2)).map(|_| if r.next(3) == 0 { Gen::Boost(Box::new(Gen::Word(w(r))), FACTORS[r.next(7) as usize]) } else { Gen::Word(w(r)) }).collect());
                Gen::Phrase(words, slot, (r.next(3) == 0).then(|| r.next(3) as u32))
            }
            _ => Gen::Word(w(r)),
        };
    }
    let kids = |r: &mut Rng, n: u64, span: bool| (0..2 + r.next(n)).map(|_| gen(r, depth - 1, span)).collect::<Vec<_>>();
    let b = |r: &mut Rng, span: bool| Box::new(gen(r, depth - 1, span));
    match r.next(13) {
        0 | 1 => Gen::Boost(b(r, span), FACTORS[r.next(7) as usize]),
        2 => Gen::And(kids(r, 2, span)),
        3 => Gen::Or(kids(r, 2, span)),
        4 => Gen::List(kids(r, 2, span)),
        5 => Gen::AndNot(b(r, span), b(r, span)),
        6 => Gen::Near(b(r, true), b(r, true), r.next(6) as u32, r.next(2) == 0),
        7 => Gen::Rel(b(r, true), b(r, true), r.next(2) == 0),
        8 => Gen::Within(b(r, true), 1 + r.next(8) as u32),
        _ => {
            let items = (0..2 + r.next(4)).map(|_| gen(r, depth - 1, span)).collect::<Vec<_>>();
            let pct = r.next(3) == 0;
            let n = if pct { [0, 34, 50, 67, 100, 150][r.next(6) as usize] } else { r.next(items.len() as u64 + 2) as u32 };
            Gen::AtLeast(n, pct, items)
        }
    }
}

fn print(g: &Gen) -> String {
    let p = |g: &Gen| format!("({})", print(g));
    let join = |v: &[Gen], op: &str| v.iter().map(p).collect::<Vec<_>>().join(op);
    match g {
        Gen::Word(w) => w.clone(),
        Gen::Fuzzy(w) => format!("{w}~1"),
        Gen::Pattern(w) => format!("{w}*"),
        Gen::Star => "*".into(),
        Gen::Phrase(words, slot, slop) => {
            let slot = slot.as_ref().map_or(String::new(), |s| format!(" [{}]", s.iter().map(print).collect::<Vec<_>>().join(" ")));
            format!("\"{}{slot}\"{}", words.join(" "), slop.map_or(String::new(), |n| format!("~{n}")))
        }
        Gen::Boost(x, f) => format!("{}^{f}", p(x)),
        Gen::And(v) => join(v, " AND "),
        Gen::Or(v) => join(v, " OR "),
        Gen::List(v) => format!("[{}]", join(v, " ")),
        Gen::AndNot(x, y) => format!("{} AND NOT {}", p(x), p(y)),
        Gen::Near(x, y, n, then) => format!("{} {}/{n} {}", p(x), if *then { "THEN" } else { "NEAR" }, p(y)),
        Gen::Rel(x, y, not) => format!("{} {}ENCLOSES {}", p(x), if *not { "NOT " } else { "" }, p(y)),
        Gen::Within(x, n) => format!("{} WITHIN {n}", p(x)),
        Gen::AtLeast(n, pct, items) => format!("AT LEAST {n}{} OF [{}]", if *pct { "%" } else { "" }, join(items, " ")),
    }
}

/// Lead's scoring walk over the written tree (its `collect_score_terms`, `for_each_term`): each
/// scoring occurrence with the product of the boosts above it, `f32` factors widened and
/// multiplied in `f64` from the root down (ruling 13), summed per term in first-occurrence
/// order; nothing for patterns, `*` and excluded sides; a boolean AT LEAST walks every item, a
/// span-context one each item once, and nothing when it lowers to the empty span (Task 6's
/// documented difference: min 0, or above the items that can match).
fn lead_walk(g: &Gen) -> Vec<(String, f64)> {
    fn add(t: &str, w: f64, out: &mut Vec<(String, f64)>) {
        match out.iter_mut().find(|(x, _)| x == t) {
            Some(e) => e.1 += w,
            None => out.push((t.to_string(), w)),
        }
    }
    fn walk(g: &Gen, w: f64, span: bool, out: &mut Vec<(String, f64)>) {
        match g {
            Gen::Word(t) | Gen::Fuzzy(t) => add(t, w, out),
            Gen::Pattern(_) | Gen::Star => {}
            Gen::Phrase(words, slot, _) => {
                words.iter().for_each(|t| add(t, w, out));
                slot.iter().flatten().for_each(|g| walk(g, w, true, out));
            }
            Gen::Boost(x, f) => walk(x, w * *f as f64, span, out),
            Gen::And(v) | Gen::Or(v) | Gen::List(v) => v.iter().for_each(|g| walk(g, w, span, out)),
            Gen::AndNot(x, _) => walk(x, w, span, out),
            Gen::Near(x, y, ..) => {
                walk(x, w, true, out);
                walk(y, w, true, out);
            }
            Gen::Rel(x, y, not) => {
                walk(x, w, true, out);
                if !*not {
                    walk(y, w, true, out);
                }
            }
            Gen::Within(x, _) => walk(x, w, true, out),
            Gen::AtLeast(_, _, items) => {
                if !(span && empty(g)) {
                    items.iter().for_each(|g| walk(g, w, span, out));
                }
            }
        }
    }
    /// Whether `g` in span context lowers to the empty span: an AT LEAST whose `min` is 0 or above
    /// its items that can match (an item that is itself empty counts, then can't match), a boost
    /// of one, or a group of one such item.
    fn empty(g: &Gen) -> bool {
        match g {
            Gen::AtLeast(n, pct, items) => {
                let len = items.len() as u64;
                let min = if *pct { (*n as u64 * len).div_ceil(100) } else { *n as u64 };
                min == 0 || min > items.iter().filter(|i| !empty(i)).count() as u64
            }
            Gen::Boost(x, _) => empty(x),
            Gen::And(v) | Gen::Or(v) | Gen::List(v) => v.len() == 1 && empty(&v[0]),
            _ => false,
        }
    }
    let mut out = Vec::new();
    walk(g, 1.0, false, &mut out);
    out
}

/// `text` as one leaf: the query and how it scores (whitespace analyzer, positions on).
fn tin_leaf(text: &str) -> std::io::Result<(Query, Weighting)> {
    let mut o = bitbm25::TinqlOptions::default();
    o.positions = true;
    Query::parse_tin_leaf(&Analyzer::whitespace(), PositionGaps::Collapse, text, &o)
}

#[test]
fn tinql_weights_equal_lead_walk() {
    let mut r = Rng(29);
    let (mut parsed, mut refused) = (0, 0);
    for _ in 0..10_000 {
        let g = gen(&mut r, 4, false);
        let text = print(&g);
        let q = match tin_leaf(&text) {
            Ok((q, _)) => q,
            Err(e) => {
                assert!(matches!(id(&e), "tinql-at-least-too-wide" | "query-too-many-patterns" | "invalid-input"), "{text}: {e}");
                refused += 1;
                continue;
            }
        };
        parsed += 1;
        let want = lead_walk(&g);
        let got: Vec<(String, f64)> = q.positive_weighted().into_iter().map(|(t, w)| (t.to_string(), w)).collect();
        let bits = |v: &[(String, f64)]| v.iter().map(|(t, w)| (t.clone(), w.to_bits())).collect::<Vec<_>>();
        assert_eq!(bits(&got), bits(&want), "{text}\n{got:?}\n{want:?}");
    }
    assert!(parsed > 9_000, "{parsed} parsed, {refused} refused");
}

#[test]
fn random_tinql_with_shape_equals_oracle() {
    let s = schema(1, true);
    let rows = oracle::random_rows(29, &s, 3_000);
    let parts = vec![build_rows(&s, &rows)];
    let mut r = Rng(31);
    let (mut tried, mut matched) = (0, 0);
    for _ in 0..2_000 {
        let text = print(&gen(&mut r, 3, false));
        let Ok((query, weight)) = tin_leaf(&text) else { continue };
        let p = Pred::Leaf { field: 0, query, weight };
        if Search::new(parts.clone(), p.clone()).is_err() {
            continue; // a bare NOT the lowering leaves (`(* AND NOT x)` alone is fine; a NOT kid of an AT LEAST isn't)
        }
        tried += 1;
        matched += !agree(&parts, &s, &rows, &p).is_empty() as usize;
    }
    assert!(tried > 1_500 && matched > 500, "{tried} tried, {matched} matched");
}

#[test]
fn dismax_tie_breaker_engine_equals_oracle() {
    // every leaf of `p` weighted by `w`: a BM25 leaf's query boosted, a constant leaf's constant scaled
    fn weighted(p: &Pred, w: f32) -> Pred {
        match p {
            Pred::Leaf { field, query, weight: Weighting::Bm25 } => Pred::Leaf { field: *field, query: Query::Boost(Box::new(query.clone()), w), weight: Weighting::Bm25 },
            Pred::Leaf { field, query, weight: Weighting::Constant(c) } => Pred::Leaf { field: *field, query: query.clone(), weight: Weighting::Constant(c * w) },
            Pred::And(v) => Pred::And(v.iter().map(|p| weighted(p, w)).collect()),
            Pred::Or(v) => Pred::Or(v.iter().map(|p| weighted(p, w)).collect()),
            other => other.clone(),
        }
    }
    let s = schema(2, true);
    let rows = oracle::random_rows(37, &s, 3_000);
    let parts = vec![build_rows(&s, &rows)];
    let mut r = Rng(37);
    let mut checked = 0;
    for _ in 0..150 {
        let child = |r: &mut Rng| {
            let field = r.next(2) as u16;
            let q = Query::Or(vec![t(&format!("t{}", r.next(12))), t(&format!("t{}", r.next(12)))]);
            // leaves only: a child is TRUE exactly where it holds a TRUE leaf, as dis-max reads it
            match r.next(4) {
                0 => Pred::Leaf { field, query: q, weight: Weighting::Constant([2.5, 0.5][r.next(2) as usize]) },
                1 => Pred::Leaf { field, query: Query::And(vec![q, t(&format!("t{}", r.next(6)))]), weight: Weighting::Bm25 },
                _ => Pred::Leaf { field, query: q, weight: Weighting::Bm25 },
            }
        };
        let children: Vec<Pred> = (0..2 + r.next(2)).map(|_| child(&mut r)).collect();
        for tb in [0.1f32, 0.5, 0.9] {
            let mut or = vec![Pred::DisMax(children.iter().map(|c| weighted(c, 1.0 - tb)).collect())];
            or.extend(children.iter().map(|c| weighted(c, tb)));
            let p = Pred::Or(or);
            agree(&parts, &s, &rows, &p);
            // (1 − t)·max + t·Σ over the children holding the row (all scores ≥ 0 here)
            let each: Vec<std::collections::HashMap<u64, f64>> = children.iter().map(|c| oracle::search(&rows, &s, c, &[]).into_iter().collect()).collect();
            for (id, got) in Search::new(parts.clone(), p.clone()).unwrap().top_k(20).unwrap() {
                let held: Vec<f64> = each.iter().filter_map(|m| m.get(&id).copied()).collect();
                let want = (1.0 - tb as f64) * held.iter().copied().fold(f64::MIN, f64::max) + tb as f64 * held.iter().sum::<f64>();
                assert!((got as f64 - want).abs() <= 1e-6 * want.abs().max(1.0), "{p:?} row {id}: {got} vs {want}");
                checked += 1;
            }
        }
    }
    assert!(checked > 1_000, "{checked}");
}

#[test]
fn pinned_terms_through_tinql() {
    let pinned = |text: &str| tin_leaf(text).unwrap().0.pinned_terms().into_iter().map(str::to_string).collect::<BTreeSet<String>>();
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
    assert_eq!(pinned("a^1.0 b"), set(&["a"]));
    assert_eq!(pinned("\"to be\"^1 or"), set(&["to", "be"]));
    assert_eq!(pinned("AT LEAST 1 OF [a^2 b]"), set(&["a"]));
}

/// A constant leaf every match holds ranks from the k lowest ids (the uniform-score path) as the
/// oracle does, its cursor's leaf TRUE; a boosted AND (the flat AND shape, boosts folded into
/// idf) ranks and counts as the oracle does.
#[test]
fn constant_leaf_and_boosted_and_agree() {
    let s = schema(1, true);
    let rows = rows_of(&[Some("a b"), Some("a"), None, Some("b a a"), Some("c"), Some("a c b"), Some("b"), Some("a a a b"), Some("c a"), Some("b b a")]);
    let parts = vec![build_rows(&s, &rows)];
    for c in [1.0f32, 2.5, 0.0, -1.0] {
        let p = Pred::Leaf { field: 0, query: t("a"), weight: Weighting::Constant(c) };
        agree(&parts, &s, &rows, &p);
        agree_cursor(&parts, &s, &rows, &p);
        let mut cur = Search::new(parts.clone(), p.clone()).unwrap().cursor();
        while let Some(h) = cur.next() {
            assert_eq!(h.unwrap().1, c);
            assert_eq!(cur.leaves(), &[bitbm25::Truth::True]);
        }
    }
    let boost = |q: Query, w: f32| Query::Boost(Box::new(q), w);
    for q in [
        Query::And(vec![boost(t("a"), 2.0), t("b")]),
        Query::And(vec![boost(boost(t("a"), 2.0), 0.5), boost(t("b"), 3.0), t("a")]),
        Query::And(vec![boost(Query::Phrase(vec!["a".into(), "b".into()]), 1.5), t("b")]),
        Query::Or(vec![boost(boost(t("c"), 2.0), 2.0), t("b")]),
    ] {
        agree(&parts, &s, &rows, &leaf(q.clone()));
        agree_cursor(&parts, &s, &rows, &leaf(q));
    }
}
