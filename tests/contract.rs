//! The engine contract's conformance suite (`docs/superpowers/specs/2026-11-25-engine-contract-design.md`).
//! It is an integration test, so it sees only what a host sees: the crate's public API.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bitbm25::{oracle, Analyzer, BuildOptions, Builder, Params, Query, Segment};

/// Every build knob the engine has, and the default: the suite runs once with each.
const TUNINGS: [&str; 3] = ["", "order=length", "order=added"];

/// A builder with `tuning`, whitespace analysis and default params.
fn builder(tuning: &str, positions: bool) -> Builder {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = positions;
    o.tuning = tuning.into();
    Builder::new(o).unwrap()
}

/// `docs` as one segment, ids from `id`.
fn segment(tuning: &str, docs: &[String], id: impl Fn(usize) -> u64) -> Segment {
    let mut b = builder(tuning, true);
    for (i, d) in docs.iter().enumerate() {
        b.add(id(i), d).unwrap();
    }
    b.finish().unwrap()
}

/// `bytes` in an 8-aligned buffer, `shift` bytes in.
struct Aligned(Vec<u64>, usize, usize);
impl Aligned {
    fn new(bytes: &[u8], shift: usize) -> Aligned {
        let mut words = vec![0u64; (bytes.len() + shift).div_ceil(8)];
        // SAFETY: the Vec<u64> holds at least bytes.len() + shift initialised bytes.
        let all = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
        all[shift..shift + bytes.len()].copy_from_slice(bytes);
        Aligned(words, shift, bytes.len())
    }
}
impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: as in `new`.
        let all = unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.0.len() * 8) };
        &all[self.1..self.1 + self.2]
    }
}

fn reopen(seg_bytes: &[u8]) -> io::Result<Segment> {
    Segment::from_bytes(Arc::new(Aligned::new(seg_bytes, 0)))
}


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

mod segments {
    use super::*;

    #[test]
    fn round_trip() {
        let docs = oracle::corpus(3000, 11, 40);
        for tuning in TUNINGS {
            let built = segment(tuning, &docs, |i| i as u64 * 7);
            let mut b = builder(tuning, true);
            docs.iter().enumerate().for_each(|(i, d)| b.add(i as u64 * 7, d).unwrap());
            let mut bytes = Vec::new();
            let written = b.write_to(&mut bytes).unwrap();
            let opened = reopen(&bytes).unwrap();
            opened.verify().unwrap();
            built.verify().unwrap();
            assert_eq!(opened.info(), written, "{tuning}");
            assert_eq!(written.bytes, bytes.len() as u64);
            let (a, b) = (built.info(), opened.info());
            assert_eq!((a.rows, a.format_version, a.params, a.positions, a.tuning), (b.rows, b.format_version, b.params, b.positions, b.tuning));
        }
    }

    #[test]
    fn unaligned_refused() {
        let mut bytes = Vec::new();
        builder("", true).write_to(&mut bytes).unwrap();
        let e = Segment::from_bytes(Arc::new(Aligned::new(&bytes, 1))).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn tuning_text() {
        let info = |t: &str| segment(t, &oracle::corpus(10, 1, 5), |i| i as u64).info().tuning;
        assert_eq!(info("order=added"), "order=added");
        assert_eq!(info("order=length"), "order=length");
        assert_eq!(info(""), "order=length");
        for bad in ["order=sideways", "color=red", "order", "order=added order=length"] {
            let mut o = BuildOptions::default();
            o.tuning = bad.into();
            assert_eq!(Builder::new(o).err().unwrap().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn options_recorded() {
        for positions in [false, true] {
            let mut o = BuildOptions::default();
            o.params = Params { k1: 0.9, b: 0.4 };
            o.positions = positions;
            let mut b = Builder::new(o).unwrap();
            b.add(5, "a b c").unwrap();
            b.add(9, "c d").unwrap();
            assert_eq!(b.rows(), 2);
            let mut bytes = Vec::new();
            let info = b.write_to(&mut bytes).unwrap();
            assert_eq!((info.rows, info.params, info.positions, info.bytes), (2, Params { k1: 0.9, b: 0.4 }, positions, bytes.len() as u64));
            assert!(info.format_version >= 1);
        }
    }

    #[test]
    fn interrupt_build() {
        let docs = oracle::corpus(5000, 3, 30);
        let adds = Arc::new(AtomicUsize::new(0));
        let seen = adds.clone();
        let mut b = builder("", true).interrupt(move || seen.load(Ordering::Relaxed) > 100);
        let mut failed = None;
        for (i, d) in docs.iter().enumerate() {
            adds.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = b.add(i as u64, d) {
                failed = Some(e);
                break;
            }
        }
        let e = match failed {
            Some(e) => e,
            None => b.finish().err().expect("an interrupted build fails"),
        };
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    }
}

mod exclusions {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// A segment of `n` rows with scattered ids, and its ids.
    fn scattered(tuning: &str, n: usize) -> (Segment, Vec<u64>) {
        let ids: Vec<u64> = (0..n as u64).map(|i| i.wrapping_mul(0x9E3779B97F4A7C15) >> 3).collect();
        (segment(tuning, &oracle::corpus(n, 5, 30), |i| ids[i]), ids)
    }

    fn dead_set(ids: &[u64], seed: u64) -> HashSet<u64> {
        ids.iter().copied().filter(|id| (id ^ seed).wrapping_mul(0x2545F4914F6CDD1D) >> 62 == 0).collect()
    }

    #[test]
    fn live_is_added_minus_excluded() {
        for tuning in TUNINGS {
            let (seg, ids) = scattered(tuning, 3000);
            let dead = dead_set(&ids, 1);
            let ex = seg.exclude(None, |id| dead.contains(&id)).unwrap();
            assert_eq!(ex.excluded(), dead.len() as u64);
            let live: HashSet<u64> = seg.live_ids(Some(&ex)).collect();
            let want: HashSet<u64> = ids.iter().copied().filter(|id| !dead.contains(id)).collect();
            assert_eq!(live, want, "{tuning}");
            assert_eq!(seg.live_ids(None).count(), ids.len());
        }
    }

    #[test]
    fn idempotent_and_cumulative() {
        let (seg, ids) = scattered("", 2000);
        let (d1, d2) = (dead_set(&ids, 1), dead_set(&ids, 2));
        let e1 = seg.exclude(None, |id| d1.contains(&id)).unwrap();
        let again = seg.exclude(Some(&e1), |id| d1.contains(&id)).unwrap();
        let bytes = |e: &bitbm25::Exclusion| {
            let mut b = Vec::new();
            e.write_to(&mut b).unwrap();
            b
        };
        assert_eq!((again.excluded(), bytes(&again)), (e1.excluded(), bytes(&e1)));
        let both = seg.exclude(Some(&e1), |id| d2.contains(&id)).unwrap();
        assert_eq!(both.excluded() as usize, d1.union(&d2).count());
    }

    #[test]
    fn dead_called_once_per_live_row() {
        for tuning in TUNINGS {
            let (seg, ids) = scattered(tuning, 1500);
            let d1 = dead_set(&ids, 3);
            let e1 = seg.exclude(None, |id| d1.contains(&id)).unwrap();
            let mut calls: HashMap<u64, u32> = HashMap::new();
            seg.exclude(Some(&e1), |id| {
                *calls.entry(id).or_default() += 1;
                false
            })
            .unwrap();
            assert!(calls.values().all(|&c| c == 1));
            let called: HashSet<u64> = calls.keys().copied().collect();
            let live: HashSet<u64> = ids.iter().copied().filter(|id| !d1.contains(id)).collect();
            assert_eq!(called, live, "{tuning}");
        }
    }

    #[test]
    fn bytes_round_trip() {
        let (seg, ids) = scattered("", 1000);
        let dead = dead_set(&ids, 4);
        let ex = seg.exclude(None, |id| dead.contains(&id)).unwrap();
        let mut b = Vec::new();
        ex.write_to(&mut b).unwrap();
        let back = seg.exclusion_from_bytes(&b).unwrap();
        assert_eq!(back.excluded(), ex.excluded());
        assert_eq!(seg.live_ids(Some(&back)).collect::<HashSet<_>>(), seg.live_ids(Some(&ex)).collect::<HashSet<_>>());
        // the same segment written out and opened again accepts it
        let mut seg_bytes = Vec::new();
        let mut bld = builder("", true);
        oracle::corpus(1000, 5, 30).iter().enumerate().for_each(|(i, d)| bld.add(ids[i], d).unwrap());
        bld.write_to(&mut seg_bytes).unwrap();
        let reopened = reopen(&seg_bytes).unwrap();
        assert_eq!(reopened.exclusion_from_bytes(&b).unwrap().excluded(), ex.excluded());
        // damaged bytes are refused
        for cut in [0, 4, b.len() / 2, b.len() - 1] {
            assert_eq!(seg.exclusion_from_bytes(&b[..cut]).err().unwrap().kind(), io::ErrorKind::InvalidData, "cut {cut}");
        }
        let mut flipped = b.clone();
        flipped[b.len() / 2] ^= 1;
        assert_eq!(seg.exclusion_from_bytes(&flipped).err().unwrap().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn other_segment_refused() {
        let (a, ids) = scattered("", 500);
        let (b, _) = scattered("order=added", 500);
        let ex = a.exclude(None, |id| id == ids[0]).unwrap();
        let mut bytes = Vec::new();
        ex.write_to(&mut bytes).unwrap();
        let e = b.exclusion_from_bytes(&bytes).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("another segment"), "{e}");
        assert_eq!(b.exclude(Some(&ex), |_| false).err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn panicking_dead_unwinds() {
        let (seg, ids) = scattered("", 800);
        let mut n = 0;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            seg.exclude(None, |_| {
                n += 1;
                if n == 10 {
                    panic!("host error");
                }
                false
            })
        }));
        assert!(r.is_err());
        let ex = seg.exclude(None, |id| id == ids[3]).unwrap();
        assert_eq!(ex.excluded(), 1);
        assert_eq!(seg.live_ids(Some(&ex)).count(), ids.len() - 1);
    }
}
