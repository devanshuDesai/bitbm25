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

/// TIN's default analysis for its two tokenizers, as the engine's analyzer text form. Hosts that
/// offer TIN's options map `tokenizer = 'unicode'` and `'whitespace'` to these.
const TIN_UNICODE: &str = "standard case=fold accents=fold maxtoken=256";
const TIN_WHITESPACE: &str = "whitespace case=fold accents=fold maxtoken=256";

mod text {
    use super::*;

    /// Each fixture line: a text, and the terms and length Lead gives it.
    fn fixtures(file: &str) -> Vec<(String, Vec<String>, usize)> {
        let path = format!("{}/fixtures/tin-analysis/{file}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap();
        text.lines()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                let terms = v["terms"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect();
                (v["text"].as_str().unwrap().to_string(), terms, v["len"].as_u64().unwrap() as usize)
            })
            .collect()
    }

    #[test]
    fn analyzer_text_forms() {
        for form in [TIN_UNICODE, TIN_WHITESPACE, "standard case=fold accents=fold stem=english stop=english maxtoken=256"] {
            let a: Analyzer = form.parse().unwrap();
            assert_eq!(a.to_string(), form);
            assert_eq!(a.to_string().parse::<Analyzer>().unwrap(), a);
        }
        for bad in ["", "standard case=maybe", "standard maxtoken=1", "whitespace stop=english", "standard case=preserve stem=english"] {
            assert_eq!(bad.parse::<Analyzer>().unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }
        assert_eq!(bitbm25::ANALYSIS_VERSION, 1);
    }

    #[test]
    fn tin_parser() {
        let ws = Analyzer::whitespace();
        let t = |s: &str| Query::Term(s.into());
        let tin = |s: &str| Query::parse_tin(&ws, s).unwrap();
        assert_eq!(tin("a b"), Query::And(vec![t("a"), t("b")]));
        assert_eq!(tin("a OR b c AND NOT d"), Query::Or(vec![t("a"), Query::And(vec![t("b"), t("c"), Query::Not(Box::new(t("d")))])]));
        assert_eq!(tin("[a, b]"), Query::Or(vec![t("a"), t("b")]));
        assert_eq!(tin("ALL OF [a b]"), Query::And(vec![t("a"), t("b")]));
        assert_eq!(tin("CONTAINS a"), t("a"));
        assert_eq!(tin(""), Query::Or(vec![]));
        for bad in ["NOT a", "\"a b\"", "a*", "a~1", "a TO b", "AT LEAST 2 OF [a b]", "[]"] {
            assert_eq!(Query::parse_tin(&ws, bad).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }
        let e = Query::parse_tin(&TIN_UNICODE.parse().unwrap(), "wi-fi").unwrap_err().to_string();
        assert!(e.contains("phrases are not supported yet"), "{e}");
    }

    #[test]
    fn default_analysis_matches_lead() {
        for (file, form) in [("unicode.jsonl", TIN_UNICODE), ("whitespace.jsonl", TIN_WHITESPACE)] {
            let a: Analyzer = form.parse().unwrap();
            let wrong: Vec<String> = fixtures(file)
                .into_iter()
                .filter_map(|(text, terms, len)| {
                    let got = a.terms(&text);
                    (got != terms || got.len() != len).then(|| format!("{text:?}: got {got:?}, Lead {terms:?}"))
                })
                .collect();
            assert!(wrong.is_empty(), "{file}: {} of the fixtures differ, first 20:\n{}", wrong.len(), wrong[..wrong.len().min(20)].join("\n"));
        }
    }
}
