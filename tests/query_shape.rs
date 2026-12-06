//! Piece 3, query shape (`docs/superpowers/specs/2026-12-04-query-shape-design.md`): `AT LEAST`,
//! boosts and constants in TINQL, the composed block test and per-leaf score contributions,
//! through the public API.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use bitbm25::oracle::{self, Row};
use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Part, PositionGaps, Pred, Query, Schema, SchemaId, Search, Value, Weighting};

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

