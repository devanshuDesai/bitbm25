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
