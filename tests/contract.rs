//! The engine contract's conformance suite (`docs/superpowers/specs/2026-11-25-engine-contract-design.md`).
//! It is an integration test, so it sees only what a host sees: the crate's public API.

use bitbm25::{oracle, Analyzer, Params, Query};

mod oracle_ref {
    use super::*;

    #[test]
    fn hand_computed_bm25() {
        let rows = [(1, "a b", false), (2, "a", false), (3, "b b b", false)];
        let got = oracle::score(&rows, &Query::Term("a".into()), Params::default(), &Analyzer::whitespace());
        let idf = 1.6f64.ln(); // N 3, df 2
        let want = [(2u64, idf * 2.2 / 1.75), (1, idf * 2.2 / 2.2)]; // avgdl 2: lengths 1 and 2
        assert_eq!(got.len(), 2);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g.0, w.0);
            assert!((g.1 - w.1).abs() < 1e-12, "{g:?} vs {w:?}");
        }
    }
}
