//! The engine contract's conformance suite (`docs/superpowers/specs/2026-11-25-engine-contract-design.md`).
//! It is an integration test, so it sees only what a host sees: the crate's public API.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use bitbm25::{merge_plan, oracle, Agg, Incompatible, AllVisible, Analyzer, BuildOptions, Builder, Exclusion, Merge, Params, Part, Pred, Query, Search, Segment, SegmentStats, Visibility};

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
        // every filter applies to every tokenizer now, so `whitespace stop=english` is valid
        let ws_stop = "whitespace case=preserve accents=preserve stop=english maxtoken=none";
        for form in [TIN_UNICODE, TIN_WHITESPACE, "standard case=fold accents=fold stem=english stop=english maxtoken=256", ws_stop] {
            let a: Analyzer = form.parse().unwrap();
            assert_eq!(a.to_string(), form);
            assert_eq!(a.to_string().parse::<Analyzer>().unwrap(), a);
        }
        for bad in ["", "standard case=maybe", "standard maxtoken=1", "whitespace stop=klingon", "standard case=preserve stem=english"] {
            assert_eq!(bad.parse::<Analyzer>().unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }
        // 2: TIN's case folding, NFC before stemming, grapheme long tokens (analysis spec, "TIN's options")
        assert_eq!(bitbm25::ANALYSIS_VERSION, 2);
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
        for bad in ["NOT a", "a^10001", "[]"] {
            assert_eq!(Query::parse_tin(&ws, bad).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }
        // a word the tokenizer splits is a phrase (piece 1+2)
        let q = Query::parse_tin(&TIN_UNICODE.parse().unwrap(), "wi-fi").unwrap();
        assert_eq!(q, Query::Phrase(vec!["wi".into(), "fi".into()]));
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

/// A test corpus split into parts: the parts, and every row as the oracle takes it.
struct Corpus {
    parts: Vec<Part>,
    rows: Vec<(u64, String, bool)>,
}

impl Corpus {
    /// `docs` as `n_parts` parts of different average lengths (each part's rows sorted by length,
    /// then cut), ids from `id`, every row excluded whose id `excluded` says.
    fn new(tuning: &str, docs: &[String], n_parts: usize, id: impl Fn(usize) -> u64, excluded: impl Fn(u64) -> bool) -> Corpus {
        let mut order: Vec<usize> = (0..docs.len()).collect();
        order.sort_by_key(|&i| (docs[i].len(), i));
        let per = docs.len().div_ceil(n_parts.max(1)).max(1);
        let mut parts = Vec::new();
        let mut rows = Vec::new();
        for chunk in order.chunks(per) {
            let mut b = builder(tuning, true);
            for &i in chunk {
                b.add(id(i), &docs[i]).unwrap();
                rows.push((id(i), docs[i].clone(), excluded(id(i))));
            }
            let seg = b.finish().unwrap();
            let ex = seg.exclude(None, &excluded).unwrap();
            parts.push(Part::new(seg, (ex.excluded() > 0).then_some(ex)));
        }
        Corpus { parts, rows }
    }

    fn oracle(&self, q: &Query) -> Vec<(u64, f64)> {
        let rows: Vec<(u64, &str, bool)> = self.rows.iter().map(|r| (r.0, r.1.as_str(), r.2)).collect();
        oracle::score(&rows, q, Params::default(), &Analyzer::whitespace())
    }

    fn search(&self, q: &Query) -> Search {
        Search::new(self.parts.clone(), q.clone()).unwrap()
    }
}

/// Every third id or so, by a hash.
fn some(id: u64) -> bool {
    id.wrapping_mul(0x9E3779B97F4A7C15) >> 61 < 2
}

mod exactness {
    use super::*;

    #[test]
    fn random() {
        let docs = oracle::corpus(6000, 17, 50);
        for tuning in TUNINGS {
            for n_parts in [1, 3, 7] {
                let c = Corpus::new(tuning, &docs, n_parts, |i| i as u64 * 3 + 1, some);
                for seed in 0..60 {
                    let q = oracle::random_query(seed, 3);
                    let want = c.oracle(&q);
                    let s = c.search(&q);
                    for k in [1, 2, 10, 100, 1000] {
                        let got = s.top_k(k).unwrap();
                        oracle::check_ranking(&got, &want, k).unwrap_or_else(|e| panic!("{tuning} {n_parts} {q:?} k={k}: {e}"));
                        assert_eq!(oracle::top_k_exhaustive(&s, k).unwrap(), got, "pruning changed {q:?}");
                    }
                }
            }
        }
    }
}

mod splitting {
    use super::*;

    #[test]
    fn same_rows_any_parts() {
        let docs = oracle::corpus(5000, 23, 40);
        for tuning in TUNINGS {
            let splits: Vec<Corpus> = [1, 2, 5].iter().map(|&n| Corpus::new(tuning, &docs, n, |i| i as u64, some)).collect();
            for seed in 100..140 {
                let q = oracle::random_query(seed, 3);
                let answers: Vec<(Vec<(u64, u32)>, u64)> = splits
                    .iter()
                    .map(|c| {
                        let s = c.search(&q);
                        (s.top_k(50).unwrap().into_iter().map(|(id, sc)| (id, sc.to_bits())).collect(), s.count(&mut AllVisible).unwrap())
                    })
                    .collect();
                assert!(answers.windows(2).all(|w| w[0] == w[1]), "{tuning} {q:?}");
            }
        }
    }
}

mod ids {
    use super::*;

    #[test]
    fn extreme_and_reused() {
        let docs = oracle::corpus(2000, 29, 30);
        // 0, u64::MAX, ctid shapes with gaps, added in descending order
        let id = |i: usize| match i {
            0 => 0,
            1 => u64::MAX,
            2 => u64::MAX - 1,
            _ => ((2000 - i as u64) << 16) | (i as u64 % 7),
        };
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, id, |_| false);
            for seed in 200..230 {
                let q = oracle::random_query(seed, 2);
                let s = c.search(&q);
                oracle::check_ranking(&s.top_k(20).unwrap(), &c.oracle(&q), 20).unwrap_or_else(|e| panic!("{q:?}: {e}"));
                assert_eq!(s.count(&mut AllVisible).unwrap(), c.oracle(&q).len() as u64);
            }
        }
        // a reused id: excluded in the old part, live in the new one, returned once from the new
        let old = segment("", &["apple apple".to_string(), "pear".to_string()], |i| [7, 8][i]);
        let new = segment("", &["apple pear pear".to_string()], |_| 7);
        let gone = old.exclude(None, |id| id == 7).unwrap();
        let s = Search::new(vec![Part::new(old, Some(gone)), Part::new(new, None)], Query::Term("apple".into())).unwrap();
        let hits = s.top_k(10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 7);
        let rows = [(7, "apple apple", true), (8, "pear", false), (7, "apple pear pear", false)];
        let want = oracle::score(&rows, &Query::Term("apple".into()), Params::default(), &Analyzer::whitespace());
        oracle::check_ranking(&hits, &want, 10).unwrap();
    }
}

mod excluded_rows {
    use super::*;

    #[test]
    fn not_returned_but_counted() {
        let docs = oracle::corpus(3000, 31, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64, some);
            for seed in 300..330 {
                let q = oracle::random_query(seed, 2);
                let want = c.oracle(&q); // excluded rows in N, df and avgdl
                let got = c.search(&q).top_k(100).unwrap();
                assert!(got.iter().all(|(id, _)| !some(*id)));
                oracle::check_ranking(&got, &want, 100).unwrap_or_else(|e| panic!("{q:?}: {e}"));
            }
        }
    }
}

mod visibility {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::ops::RangeInclusive;

    /// A host with some rows visible. `all_visible` answers truthfully, except where `fickle` makes
    /// it say false (at random, every other call, or to all but wide ranges); it records every range
    /// it said true to, and every `count_visible` call.
    struct Host {
        visible: HashSet<u64>,
        ids: Vec<u64>, // every id the host holds, sorted
        fickle: u32,   // 0 truthful, 1 random falses, 2 alternate, 3 true to ranges of over 1,000 ids alone
        calls: u64,
        true_ranges: Vec<RangeInclusive<u64>>,
        passed: Vec<Vec<u64>>,
        alone: u64,        // its `rows_alone`
        whole: Cell<bool>, // it was asked `sees_everything` or about more than a row
    }

    impl Visibility for Host {
        fn rows_alone(&self) -> u64 {
            self.alone
        }
        fn sees_everything(&self) -> bool {
            self.whole.set(true);
            false
        }
        fn all_visible(&mut self, r: RangeInclusive<u64>) -> bool {
            self.calls += 1;
            if r.start() != r.end() {
                self.whole.set(true);
            }
            let lo = self.ids.partition_point(|&i| i < *r.start());
            let truth = self.ids[lo..].iter().take_while(|&&i| i <= *r.end()).all(|i| self.visible.contains(i));
            let say = truth
                && match self.fickle {
                    0 => true,
                    1 => self.calls.wrapping_mul(0x9E3779B97F4A7C15) >> 63 == 0,
                    2 => self.calls.is_multiple_of(2),
                    _ => r.end() - r.start() > 1_000,
                };
            if say {
                self.true_ranges.push(r);
            }
            say
        }
        fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
            self.passed.push(ids.to_vec());
            Ok(ids.iter().filter(|i| self.visible.contains(i)).count() as u64)
        }
    }

    fn host(c: &Corpus, fickle: u32, visible: impl Fn(u64) -> bool) -> Host {
        let mut ids: Vec<u64> = c.rows.iter().map(|r| r.0).collect();
        ids.sort_unstable();
        Host { visible: ids.iter().copied().filter(|&i| visible(i)).collect(), ids, fickle, calls: 0, true_ranges: vec![], passed: vec![], alone: 0, whole: Cell::new(false) }
    }

    fn check(c: &Corpus, q: &Query, fickle: u32, visible: impl Fn(u64) -> bool) -> Host {
        let mut host = host(c, fickle, visible);
        let got = c.search(q).count(&mut host).unwrap();
        check_counted(c, q, &host, got);
        host
    }

    /// `got` is the visible rows of `c` that match `q`, and `host` was asked about them as promised.
    fn check_counted(c: &Corpus, q: &Query, host: &Host, got: u64) {
        let matching: Vec<u64> = c.oracle(q).into_iter().map(|w| w.0).collect();
        assert_eq!(got, matching.iter().filter(|i| host.visible.contains(i)).count() as u64, "{q:?}");
        let in_true = |id: u64| host.true_ranges.iter().any(|r| r.contains(&id));
        let mut seen = HashSet::new();
        for call in &host.passed {
            assert!(call.windows(2).all(|w| w[0] < w[1]), "ids ascend within a call");
            for &id in call {
                assert!(!in_true(id), "{id} lies in a range said true to, yet was passed");
                assert!(seen.insert(id), "{id} passed twice");
            }
        }
        let want: HashSet<u64> = matching.into_iter().filter(|&id| !in_true(id)).collect();
        assert_eq!(seen, want, "every other matching row is passed exactly once");
    }

    #[test]
    fn exact_under_random_maps() {
        let docs = oracle::corpus(4000, 37, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| ((i as u64 / 3) << 16) | (i as u64 % 3), some);
            for seed in 400..420 {
                let q = oracle::random_query(seed, 2);
                for fickle in [0, 1] {
                    check(&c, &q, fickle, |id| (id >> 16) % 5 != 0); // whole pages hidden
                    check(&c, &q, fickle, |id| id.wrapping_mul(0x2545F4914F6CDD1D) >> 60 != 0); // scattered rows hidden
                }
            }
        }
    }

    /// A block's rows can span the heap, since a segment orders them by length: one hidden page among
    /// them sends the host the rows on that page, not every row of the block.
    #[test]
    fn only_rows_of_hidden_pages_are_passed() {
        let docs = oracle::corpus(20_000, 38, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, |i| ((i as u64 / 20) << 16) | (i as u64 % 20), some);
            let hidden = |id: u64| (id >> 16) % 100 == 7;
            for q in [Query::Term("t0".into()), Query::Or(vec![Query::Term("t3".into()), Query::Term("t9".into())])] {
                let host = check(&c, &q, 0, |id| !hidden(id));
                let passed: Vec<u64> = host.passed.concat();
                assert!(!passed.is_empty() && passed.iter().all(|&id| hidden(id)), "{tuning} {q:?}: {} rows passed, {} on hidden pages", passed.len(), passed.iter().filter(|&&id| hidden(id)).count());
            }
        }
    }

    /// Where no row is known visible, asking about rows alone is given up after a block or two.
    #[test]
    fn rows_are_not_asked_about_in_vain() {
        let docs = oracle::corpus(20_000, 39, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, |i| i as u64, some);
            let host = check(&c, &Query::Term("t0".into()), 0, |_| false);
            let (passed, blocks) = (host.passed.concat().len() as u64, docs.len() as u64 / 64 + 2);
            assert!(passed > 5_000 && host.calls <= blocks + 2 * 64, "{tuning}: {} questions about {passed} rows in {blocks} blocks", host.calls);
        }
    }

    /// The blocks a count with `vis` read.
    fn blocks_read(s: Search, vis: &mut impl Visibility) -> u64 {
        let s = s.with_counters();
        s.count(vis).unwrap();
        s.counters().blocks_scored
    }

    /// An append-only table: three segments of ascending ids, with hidden rows in the last alone.
    /// Every block is read once, and the first two segments are asked about whole once counts have
    /// read as many of their ids as they have rows.
    #[test]
    fn a_count_searches_once() {
        const ROWS: u64 = 3_000;
        let docs = oracle::corpus(3 * ROWS as usize, 44, 40);
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t1".into())]);
        for tuning in TUNINGS {
            let mut c = Corpus { parts: vec![], rows: vec![] };
            for (p, chunk) in docs.chunks(ROWS as usize).enumerate() {
                let id = |i: usize| p as u64 * ROWS + i as u64;
                let gone = |id: u64| p == 1 && some(id); // the second segment has excluded rows too
                let seg = segment(tuning, chunk, id);
                let ex = seg.exclude(None, gone).unwrap();
                c.parts.push(Part::new(seg, (p == 1).then_some(ex)));
                c.rows.extend(chunk.iter().enumerate().map(|(i, d)| (id(i), d.clone(), gone(id(i)))));
            }
            let seen = |id: u64| id < 2 * ROWS || id % 100 != 7;
            let each: [u64; 3] = c.parts.iter().map(|p| blocks_read(Search::new(vec![p.clone()], q.clone()).unwrap(), &mut AllVisible)).collect::<Vec<_>>().try_into().unwrap();
            let (first, second) = (0..=ROWS - 1, ROWS..=2 * ROWS - 1);
            let mut hosts = Vec::new();
            for _ in 0..6 {
                assert_eq!(blocks_read(c.search(&q), &mut host(&c, 0, seen)), each.iter().sum::<u64>(), "{tuning}: a block is read once, hidden rows or not");
                hosts.push(check(&c, &q, 0, seen));
            }
            let (early, late) = (&hosts[0], &hosts[5]);
            assert!(!early.true_ranges.contains(&first) && late.true_ranges.contains(&first) && late.true_ranges.contains(&second), "{tuning}");
            // a question for each of the first two, in place of one for each of their blocks; none for
            // the last, whose range would never be said true to
            assert_eq!(late.calls, early.calls - each[0] - each[1] + 2, "{tuning}");
            // any query, and answers that vary, once counts ask about whole segments
            for seed in 700..720 {
                for fickle in 0..3 {
                    check(&c, &oracle::random_query(seed, 2), fickle, seen);
                }
            }
        }
    }

    /// A row that must be checked by its own block, whose id lies in the range of another segment
    /// that was counted whole, is counted from that answer: a search of a text, and of a tree.
    #[test]
    fn a_whole_segments_range_covers_other_segments_rows() {
        let even: Vec<u64> = (0..1_000).map(|i| 2 * i).collect();
        let odd: Vec<u64> = (0..2_000).map(|i| 2 * i + 1).collect();
        let a = Query::Term("a".into());
        for tuning in TUNINGS {
            let part = |ids: &[u64]| Part::new(segment(tuning, &vec!["a".to_string(); ids.len()], |i| ids[i]), None);
            let rows = |ids: &[u64]| ids.iter().map(|&id| (id, "a".to_string(), false)).collect::<Vec<_>>();
            let first = Corpus { parts: vec![part(&even)], rows: rows(&even) };
            for _ in 0..4 {
                check(&first, &a, 0, |_| true); // until its range is made
            }
            let c = Corpus { parts: vec![first.parts[0].clone(), part(&odd)], rows: [rows(&even), rows(&odd)].concat() };
            let tree = Pred::Not(Box::new(Query::Term("b".into()).into())); // every row, as `a`
            for search in [c.search(&a), Search::new(c.parts.clone(), tree).unwrap()] {
                let mut h = host(&c, 3, |id| id <= 1_998 || id % 3 == 0);
                let got = search.count(&mut h).unwrap();
                check_counted(&c, &a, &h, got);
                assert_eq!(h.true_ranges, [0..=1_998], "{tuning}");
                assert_eq!(h.passed.concat().len(), 1_001, "{tuning}: the odd ids past 1,998");
            }
        }
    }

    /// A host that prefers it is asked about each row alone where the rows its terms are in say that
    /// few can match, and as before where more can.
    #[test]
    fn a_few_matches_are_asked_about_alone() {
        let docs = oracle::corpus(4000, 45, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64 * 7 % 4001, some);
            let whole = |q: &Query, alone: u64, fickle: u32| {
                let leaf = |query: &Query| -> Pred { query.clone().into() };
                let tree = Pred::And(vec![leaf(q), Pred::Or(vec![leaf(q), leaf(&Query::Term("nowhere".into()))])]);
                let asked = [c.search(q), Search::new(c.parts.clone(), tree).unwrap()].map(|search| {
                    let mut h = Host { alone, ..host(&c, fickle, |id| id % 5 != 0) };
                    let got = search.count(&mut h).unwrap();
                    check_counted(&c, q, &h, got);
                    h.whole.get()
                });
                assert_eq!(asked[0], asked[1], "{tuning}: {q:?}, as text and as a tree");
                asked[0]
            };
            let term = |t: &str| Query::Term(t.into());
            let holds = |t: &str| c.rows.iter().filter(|r| r.1.split_whitespace().any(|w| w == t)).count() as u64;
            let (a, b) = (holds("t9"), holds("t12"));
            assert!(a > b && b > 10, "{a} {b}");
            let both = vec![term("t9"), term("t12")];
            for (q, most) in [(term("t9"), a), (Query::Or(both.clone()), a + b), (Query::And(both), b), (Query::Phrase(vec!["t9".into(), "t12".into()]), b)] {
                assert!(!whole(&q, most, 0), "{tuning}: {q:?} can match {most} rows");
                assert!(whole(&q, most - most / 3, 0), "{tuning}: {q:?} can match more");
            }
            for seed in 800..830 {
                for fickle in 0..3 {
                    assert!(!whole(&oracle::random_query(seed, 2), u64::MAX, fickle), "{tuning}: {seed}");
                }
            }
        }
    }

    /// More rows to check than one call takes: each call has 65,536 at most, and an error of one ends
    /// the count.
    #[test]
    fn rows_to_check_go_a_chunk_at_a_time() {
        struct Fails(u32);
        impl Visibility for Fails {
            fn all_visible(&mut self, _: RangeInclusive<u64>) -> bool {
                false
            }
            fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
                self.0 += 1;
                match self.0 {
                    2 => Err(io::Error::other("the host's own")),
                    _ => Ok(ids.len() as u64),
                }
            }
        }
        const ROWS: u64 = 140_000;
        let q = Query::Term("a".into());
        let c = Corpus::new("", &vec!["a".to_string(); ROWS as usize], 1, |i| i as u64 * 37 % ROWS, |_| false);
        let h = check(&c, &q, 0, |id| id % 100 == 0);
        assert!(h.passed.len() == 3 && h.passed.iter().all(|ids| ids.len() <= 1 << 16), "{:?}", h.passed.iter().map(Vec::len).collect::<Vec<_>>());
        let mut fails = Fails(0);
        assert_eq!(c.search(&q).count(&mut fails).unwrap_err().to_string(), "the host's own");
        assert_eq!(fails.0, 2, "none is called after it");
    }

    /// Three blocks in four hold a phrase's words and not the phrase. They have no rows to ask about,
    /// and don't keep a row of another block from being found in a range said true to (`check`: such a
    /// row is not passed). The ids are spread, so that the blocks' ranges overlap.
    #[test]
    fn blocks_without_the_phrase_are_not_asked_about() {
        let docs: Vec<String> = (0..6_400).map(|i| if i / 64 % 4 == 0 && i % 5 == 0 { "a b".into() } else { "b a".into() }).collect();
        let phrase = Query::Phrase(vec!["a".into(), "b".into()]);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, |i| i as u64 * 37 % 6_400, |_| false);
            let mut hosts = Vec::new();
            for fickle in 0..3 {
                for hidden in [3, u64::MAX] {
                    hosts.push(check(&c, &phrase, fickle, |id| id != hidden));
                    let mut h = host(&c, fickle, |id| id != hidden);
                    let n = c.search(&phrase).aggregate(&[Agg::Count(None)], &[], &mut h).unwrap().groups[0].rows;
                    assert_eq!(n, c.oracle(&phrase).iter().filter(|w| w.0 != hidden).count() as u64, "{tuning}");
                    hosts.push(h);
                }
            }
            assert!(hosts.iter().flat_map(|h| &h.true_ranges).all(|r| !r.is_empty()), "{tuning}: asked about no rows");
        }
    }

    #[test]
    fn fickle_host() {
        let docs = oracle::corpus(3000, 41, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, |i| i as u64, |_| false);
            for seed in 500..515 {
                check(&c, &oracle::random_query(seed, 2), 2, |id| id % 97 != 0);
            }
        }
    }

    #[test]
    fn all_visible_is_plain_count() {
        let docs = oracle::corpus(3000, 43, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64, some);
            for seed in 600..640 {
                let q = oracle::random_query(seed, 3);
                assert_eq!(c.search(&q).count(&mut AllVisible).unwrap(), c.oracle(&q).len() as u64, "{q:?}");
            }
        }
    }
}

mod cursor {
    use super::*;

    #[test]
    fn prefixes_equal_top_k() {
        let docs = oracle::corpus(5000, 47, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64, some);
            for seed in 700..715 {
                let s = c.search(&oracle::random_query(seed, 2));
                let all: Vec<(u64, f32)> = s.clone().cursor().map(Result::unwrap).collect();
                for n in [1, 10, 11, 500] {
                    let k = s.top_k(n).unwrap();
                    assert_eq!(&all[..k.len()], &k[..]);
                }
                assert_eq!(all.len() as u64, s.count(&mut AllVisible).unwrap());
            }
        }
    }

    #[test]
    fn outlives_handles() {
        let docs = oracle::corpus(3000, 53, 40);
        let c = Corpus::new("", &docs, 2, |i| i as u64, some);
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t1".into())]);
        let want = c.oracle(&q).len();
        let cursor = c.search(&q).cursor();
        drop(c);
        assert_eq!(cursor.map(Result::unwrap).count(), want);
    }

    #[test]
    fn for_each_once_and_breaks() {
        let docs = oracle::corpus(3000, 59, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64, some);
            let q = oracle::random_query(801, 2);
            let s = c.search(&q);
            let mut seen = Vec::new();
            s.for_each(|id| {
                seen.push(id);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
            seen.sort_unstable();
            let mut want: Vec<u64> = c.oracle(&q).into_iter().map(|w| w.0).collect();
            want.sort_unstable();
            assert_eq!(seen, want);
            let mut n = 0;
            s.for_each(|_| {
                n += 1;
                if n == 5 { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
            })
            .unwrap();
            assert_eq!(n, 5.min(want.len()));
        }
    }
}

mod interrupts {
    use super::*;

    /// A count told to stop at any of its questions fails, whatever it was doing, and leaves the
    /// segments fit for the next one. Rows are hidden in the second segment alone, so that the first
    /// comes to be asked about whole.
    #[test]
    fn count_at_every_point() {
        struct Hides(u64);
        impl Visibility for Hides {
            fn all_visible(&mut self, r: std::ops::RangeInclusive<u64>) -> bool {
                !r.contains(&self.0)
            }
            fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
                Ok(ids.iter().filter(|&&id| id != self.0).count() as u64)
            }
        }
        let docs = vec!["a b".to_string(); 400];
        for q in [Query::Term("a".into()), Query::Phrase(vec!["a".into(), "b".into()])] {
            let mut stopped = 0;
            for at in 0.. {
                let c = Corpus::new("", &docs, 2, |i| i as u64, |_| false);
                let asked = Arc::new(AtomicUsize::new(0));
                let mut done = 0;
                for _ in 0..3 {
                    let asked = asked.clone();
                    match c.search(&q).interrupt(move || asked.fetch_add(1, Ordering::Relaxed) == at).count(&mut Hides(300)) {
                        Ok(n) => (assert_eq!(n, 399, "{q:?}, stop at {at}"), done += 1).1,
                        Err(e) => assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{q:?}, stop at {at}"),
                    }
                }
                assert!(done >= 2, "{q:?}, stop at {at}: one count is stopped, the others aren't");
                if done == 3 {
                    break;
                }
                stopped += 1;
            }
            assert!(stopped > 10, "{q:?}: {stopped} places to stop at");
        }
    }

    /// A count told to stop once its search is over, while it goes through many rows to check, stops
    /// soon: before it passes any on, and where it passes none.
    #[test]
    fn count_among_rows_to_check() {
        struct Stops {
            stop: Arc<AtomicBool>,
            alone: bool, // what it says of a row asked about alone, which is when it stops the count
            asked: usize,
            passed: usize,
        }
        impl Visibility for Stops {
            fn all_visible(&mut self, r: std::ops::RangeInclusive<u64>) -> bool {
                let alone = r.start() == r.end();
                if alone {
                    self.stop.store(true, Ordering::Relaxed);
                    self.asked += 1;
                }
                alone && self.alone
            }
            fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
                self.passed += 1;
                Ok(ids.len() as u64)
            }
        }
        let c = Corpus::new("", &vec!["a".to_string(); 140_000], 1, |i| i as u64, |_| false);
        for alone in [false, true] {
            let stop = Arc::new(AtomicBool::new(false));
            let mut h = Stops { stop: stop.clone(), alone, asked: 0, passed: 0 };
            let s = c.search(&Query::Term("a".into())).interrupt(move || stop.load(Ordering::Relaxed));
            assert_eq!(s.count(&mut h).unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert!(h.asked > 0 && h.asked <= 1 << 16 && h.passed == 0, "{alone}: asked about {}, {} calls", h.asked, h.passed);
        }
    }

    #[test]
    fn search() {
        let docs = oracle::corpus(4000, 61, 40);
        let c = Corpus::new("", &docs, 2, |i| i as u64, |_| false);
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t3".into())]);
        let s = c.search(&q).interrupt(|| true);
        assert_eq!(s.top_k(10).unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(s.count(&mut AllVisible).unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(s.for_each(|_| std::ops::ControlFlow::Continue(())).unwrap_err().kind(), io::ErrorKind::Interrupted);
        // true after the first refill: the hits already read stay, then an Err item, then the end
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = flag.clone();
        let mut cur = c.search(&q).interrupt(move || f.load(Ordering::Relaxed)).cursor();
        assert!(cur.next().unwrap().is_ok());
        flag.store(true, Ordering::Relaxed);
        let mut ok = 1;
        let err = loop {
            match cur.next() {
                Some(Ok(_)) => ok += 1,
                Some(Err(e)) => break e,
                None => panic!("the cursor ended without the error"),
            }
        };
        assert!(ok > 0);
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(cur.next().is_none());
    }
}

mod matching {
    use super::*;

    #[test]
    fn matcher_agrees_with_search() {
        let docs = oracle::corpus(2000, 67, 30);
        let c = Corpus::new("", &docs, 2, |i| i as u64, |_| false);
        let a = Analyzer::whitespace();
        for seed in 900..1000 {
            let q = oracle::random_query(seed, 3);
            let m = q.matcher().unwrap();
            let mut hits = std::collections::HashSet::new();
            c.search(&q).for_each(|id| {
                hits.insert(id);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
            for (id, text, _) in &c.rows {
                assert_eq!(m.matches(&a, text).unwrap(), hits.contains(id), "{q:?} on row {id}");
            }
        }
    }

    #[test]
    fn empty_queries() {
        let docs = oracle::corpus(500, 71, 20);
        let c = Corpus::new("", &docs, 2, |i| i as u64, |_| false);
        let stop: Analyzer = "standard stop=english".parse().unwrap();
        for q in [Query::parse_tin(&TIN_UNICODE.parse().unwrap(), "!!").unwrap(), Query::parse_tin(&stop, "the of and").unwrap()] {
            let s = c.search(&q);
            assert!(s.top_k(10).unwrap().is_empty());
            assert_eq!(s.count(&mut AllVisible).unwrap(), 0);
            assert_eq!(s.clone().cursor().count(), 0);
            s.for_each(|_| panic!("nothing matches")).unwrap();
            assert!(c.rows.iter().all(|(_, t, _)| !q.matcher().unwrap().matches(&Analyzer::whitespace(), t).unwrap()));
        }
    }
}

mod types {
    use super::*;

    #[test]
    fn send_sync() {
        fn both<T: Send + Sync + 'static>() {}
        fn send<T: Send + 'static>() {}
        both::<Segment>();
        both::<Exclusion>();
        both::<Search>();
        both::<bitbm25::Matcher>();
        both::<Part>();
        send::<bitbm25::Cursor>();
    }
}

/// A fresh, empty directory for one test's scratch files, removed afterwards.
struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("bitbm25-contract-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }
    fn is_empty(&self) -> bool {
        std::fs::read_dir(&self.0).unwrap().next().is_none()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A writer that fails with `StorageFull` once `left` bytes are written.
struct Full {
    left: usize,
    got: usize,
}
impl io::Write for Full {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"));
        }
        let n = b.len().min(self.left);
        self.left -= n;
        self.got += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn merged(parts: Vec<Part>, scratch: &Scratch) -> Segment {
    let mut out = Vec::new();
    let info = Merge::new(parts).unwrap().scratch(&scratch.0).write_to(&mut out).unwrap();
    assert_eq!(info.bytes, out.len() as u64);
    let seg = reopen(&out).unwrap();
    seg.verify().unwrap();
    seg
}

mod merges {
    use super::*;

    #[test]
    fn equals_oracle_over_live_rows() {
        let docs = oracle::corpus(6000, 73, 40);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 3, |i| i as u64 * 5, some);
            let scratch = Scratch::new(&format!("oracle{}", tuning.len()));
            let seg = merged(c.parts.clone(), &scratch);
            assert!(scratch.is_empty());
            let live: Vec<(u64, String, bool)> = c.rows.iter().filter(|r| !r.2).cloned().collect();
            assert_eq!(seg.info().rows, live.len() as u64);
            let after = Corpus { parts: vec![Part::new(seg.clone(), None)], rows: live };
            for seed in 1000..1050 {
                let q = oracle::random_query(seed, 3);
                oracle::check_ranking(&after.search(&q).top_k(50).unwrap(), &after.oracle(&q), 50).unwrap_or_else(|e| panic!("{tuning} {q:?}: {e}"));
            }
            let mut ids: Vec<u64> = seg.live_ids(None).collect();
            ids.sort_unstable();
            let mut want: Vec<u64> = after.rows.iter().map(|r| r.0).collect();
            want.sort_unstable();
            assert_eq!(ids, want, "ids kept");
        }
    }

    #[test]
    fn threads_same_bytes() {
        let c = Corpus::new("", &oracle::corpus(8000, 127, 40), 3, |i| i as u64, some);
        let bytes = |threads: usize, scratch: bool| {
            let dir = Scratch::new(&format!("threads{threads}{scratch}"));
            let mut m = Merge::new(c.parts.clone()).unwrap().threads(threads);
            if scratch {
                m = m.scratch(&dir.0);
            }
            let mut out = Vec::new();
            m.write_to(&mut out).unwrap();
            assert!(dir.is_empty());
            out
        };
        let one = bytes(1, true);
        for (threads, scratch) in [(2, true), (4, true), (3, false), (1, false)] {
            assert!(bytes(threads, scratch) == one, "{threads} threads, scratch {scratch}");
        }
    }

    #[test]
    fn keeps_tuning() {
        let docs = oracle::corpus(500, 79, 20);
        let old = segment("order=added", &docs[..250], |i| i as u64);
        let new = segment("order=length", &docs[250..], |i| 1000 + i as u64);
        let scratch = Scratch::new("tuning");
        assert_eq!(merged(vec![Part::new(old, None), Part::new(new, None)], &scratch).info().tuning, "order=added");
    }

    #[test]
    fn refuses_mixed() {
        let a = segment("", &oracle::corpus(10, 1, 5), |i| i as u64);
        let mut o = BuildOptions::default();
        o.params = Params { k1: 2.0, b: 0.5 };
        let mut b = Builder::new(o).unwrap();
        b.add(99, "t1").unwrap();
        let b = b.finish().unwrap();
        assert_eq!(Merge::new(vec![Part::new(a.clone(), None), Part::new(b, None)]).err().unwrap().kind(), io::ErrorKind::InvalidInput);
        let mut nopos = builder("", false);
        nopos.add(98, "t1").unwrap();
        let nopos = nopos.finish().unwrap();
        assert_eq!(Merge::new(vec![Part::new(a, None), Part::new(nopos, None)]).err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn out_of_memory_first() {
        let c = Corpus::new("", &oracle::corpus(3000, 83, 40), 2, |i| i as u64, |_| false);
        let scratch = Scratch::new("oom");
        let m = Merge::new(c.parts.clone()).unwrap();
        let need = m.memory_needed();
        assert!(need > 0);
        let mut w = Full { left: usize::MAX, got: 0 };
        let e = m.memory(need - 1).scratch(&scratch.0).write_to(&mut w).unwrap_err();
        assert_eq!((e.kind(), w.got), (io::ErrorKind::OutOfMemory, 0));
        assert!(scratch.is_empty());
    }

    #[test]
    fn scratch_left_empty() {
        let c = Corpus::new("", &oracle::corpus(3000, 89, 40), 3, |i| i as u64, some);
        let scratch = Scratch::new("empty");
        merged(c.parts.clone(), &scratch);
        assert!(scratch.is_empty());
        for left in [0, 1, 4095, 100_000] {
            let e = Merge::new(c.parts.clone()).unwrap().scratch(&scratch.0).write_to(&mut Full { left, got: 0 }).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::StorageFull, "{left}");
            assert!(scratch.is_empty(), "{left}");
        }
    }

    #[test]
    fn interrupted() {
        let c = Corpus::new("", &oracle::corpus(4000, 97, 40), 2, |i| i as u64, |_| false);
        let scratch = Scratch::new("interrupt");
        let e = Merge::new(c.parts.clone()).unwrap().scratch(&scratch.0).interrupt(|| true).write_to(&mut Vec::new()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(scratch.is_empty());
    }

    /// Appends segments of `sizes`, applying the plan after each; checks the bounds after every step.
    fn simulate(sizes: impl IntoIterator<Item = u64>) {
        let mut segs: Vec<(u64, u32)> = Vec::new(); // (rows, most rewrites any of its rows has had)
        let mut total = 0u64;
        for size in sizes {
            segs.push((size, 0));
            total += size;
            let stats: Vec<SegmentStats> = segs.iter().map(|&(rows, _)| SegmentStats::new(rows, 0, rows * 100)).collect();
            let groups = merge_plan(&stats, 0.2);
            let mut seen = std::collections::HashSet::new();
            for g in &groups {
                assert!(!g.is_empty() && g.windows(2).all(|w| w[1] == w[0] + 1), "contiguous: {groups:?}");
                assert!(g.iter().all(|&i| seen.insert(i)), "disjoint: {groups:?}");
            }
            for g in groups.iter().rev() {
                let rows = g.iter().map(|&i| segs[i].0).sum();
                let rewrites = g.iter().map(|&i| segs[i].1).max().unwrap() + 1;
                segs.splice(g[0]..=g[g.len() - 1], [(rows, rewrites)]);
            }
            let bound = 2.0 * (total.max(2) as f64).log2() + 2.0;
            assert!(segs.len() as f64 <= bound, "{} segments for {total} rows", segs.len());
            let most = segs.iter().map(|s| s.1).max().unwrap();
            assert!(most as f64 <= bound, "a row rewritten {most} times for {total} rows");
        }
    }

    #[test]
    fn plan_bounds() {
        simulate((1..=1000).rev());
        simulate(std::iter::repeat_n(1, 10_000));
        simulate(1..=1000);
        let mut x = 7u64;
        simulate((0..500).map(|_| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            1 + (x >> 33) % 10_000
        }));
        simulate((0..1000).map(|i| if i % 2 == 0 { 1000 } else { 1 }));
    }

    #[test]
    fn plan_rewrites_excluded() {
        let stats = |excluded| [SegmentStats::new(100_000, 0, 1), SegmentStats::new(1000, excluded, 1)];
        assert!(merge_plan(&stats(250), 0.2).contains(&vec![1]));
        assert!(!merge_plan(&stats(150), 0.2).contains(&vec![1]));
    }
}

mod empty {
    use super::*;

    #[test]
    fn everything_on_nothing() {
        let none = builder("", true).finish().unwrap();
        let docs = oracle::corpus(300, 101, 20);
        let full = segment("", &docs, |i| i as u64);
        let gone = full.exclude(None, |_| true).unwrap();
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t1".into())]);
        for parts in [vec![Part::new(none.clone(), None)], vec![Part::new(full.clone(), Some(gone.clone()))], vec![]] {
            let s = Search::new(parts.clone(), q.clone()).unwrap();
            assert!(s.top_k(10).unwrap().is_empty());
            assert_eq!(s.count(&mut AllVisible).unwrap(), 0);
            assert_eq!(s.clone().cursor().count(), 0);
            s.for_each(|_| panic!("nothing")).unwrap();
            let scratch = Scratch::new(&format!("nothing{}", parts.len()));
            let out = merged(parts, &scratch);
            assert_eq!(out.info().rows, 0);
        }
        let stats = [SegmentStats::new(0, 0, 0), SegmentStats::new(300, 300, 10)];
        let plan = merge_plan(&stats, 0.2);
        assert!(plan.iter().flatten().count() <= 2);
        assert!(merge_plan(&[], 0.2).is_empty());
    }
}

/// A small segment's bytes, and the docs and ids it holds.
fn small_bytes(n: usize) -> (Vec<u8>, Vec<String>) {
    let docs = oracle::corpus(n, 103, 12);
    let mut b = builder("", true);
    docs.iter().enumerate().for_each(|(i, d)| b.add(i as u64, d).unwrap());
    let mut bytes = Vec::new();
    b.write_to(&mut bytes).unwrap();
    (bytes, docs)
}

/// A query over `seg`, panics caught: whatever happens, it must not be undefined behaviour.
fn poke(seg: &Segment) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(s) = Search::new(vec![Part::new(seg.clone(), None)], Query::Or(vec![Query::Term("t0".into()), Query::Term("t1".into())])) {
            let _ = s.top_k(5);
            let _ = s.count(&mut AllVisible);
        }
    }));
}

mod bytes {
    use super::*;

    fn incompatible(e: &io::Error) -> &Incompatible {
        match bitbm25::diagnostic(&e) { Some(bitbm25::Diagnostic::Incompatible(i)) => i, _ => panic!("not Incompatible: {e}") }
    }

    #[test]
    fn wrong_version_incompatible() {
        let (mut bytes, _) = small_bytes(200);
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        let e = reopen(&bytes).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let i = incompatible(&e);
        assert_eq!((i.what, i.found), ("segment", 99));
        assert_eq!(i.supported, bitbm25::SEGMENT_FORMATS);
        let (bytes, _) = small_bytes(200);
        let seg = reopen(&bytes).unwrap();
        let mut ex = Vec::new();
        seg.exclude(None, |id| id == 3).unwrap().write_to(&mut ex).unwrap();
        ex[4..8].copy_from_slice(&7u32.to_le_bytes());
        let e = seg.exclusion_from_bytes(&ex).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!((incompatible(&e).what, incompatible(&e).found), ("exclusion", 7));
        assert!(bitbm25::EXCLUSION_FORMATS.contains(&1));
    }

    #[test]
    fn flips_and_truncation() {
        let (bytes, _) = small_bytes(400);
        let mut x = 11u64;
        for _ in 0..2000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let (at, bit) = ((x >> 33) as usize % bytes.len(), (x >> 20) as u8 % 8);
            let mut b = bytes.clone();
            b[at] ^= 1 << bit;
            let caught = std::panic::catch_unwind(|| reopen(&b).and_then(|s| s.verify_deep()).is_err());
            assert_eq!(caught.ok(), Some(true), "a flip at byte {at} went unnoticed, or panicked");
        }
        for i in 0..50 {
            let cut = bytes.len() * i / 50;
            let caught = std::panic::catch_unwind(|| reopen(&bytes[..cut]).and_then(|s| s.verify_deep()).is_err());
            assert_eq!(caught.ok(), Some(true), "truncation at {cut}");
        }
    }

    #[test]
    fn unverified_no_ub() {
        // flipped, never verified: errors, panics or wrong answers, never UB (Miri runs `miri_` below)
        let (bytes, _) = small_bytes(400);
        for at in (0..bytes.len()).step_by(37) {
            let mut b = bytes.clone();
            b[at] ^= 0x5a;
            if let Ok(seg) = reopen(&b) {
                poke(&seg);
            }
        }
    }

    #[test]
    fn miri_flipped_bytes() {
        let (bytes, _) = small_bytes(40);
        for at in [0, 8, 70, 200, bytes.len() / 2, bytes.len() - 9, bytes.len() - 1] {
            let mut b = bytes.clone();
            b[at] ^= 0xff;
            if let Ok(seg) = reopen(&b) {
                let _ = seg.verify_deep();
                poke(&seg);
            }
        }
        let seg = reopen(&bytes).unwrap();
        seg.verify().unwrap();
        poke(&seg);
    }

    #[test]
    fn failing_writer() {
        let docs = oracle::corpus(2000, 107, 30);
        let seg = segment("", &docs, |i| i as u64);
        let ex = seg.exclude(None, |id| id % 3 == 0).unwrap();
        let size = seg.info().bytes as usize;
        for left in [0, 1, 4095, size / 2] {
            let mut b = builder("", true);
            docs.iter().enumerate().for_each(|(i, d)| b.add(i as u64, d).unwrap());
            assert_eq!(b.write_to(&mut Full { left, got: 0 }).unwrap_err().kind(), io::ErrorKind::StorageFull, "builder {left}");
            let scratch = Scratch::new(&format!("full{left}"));
            let m = Merge::new(vec![Part::new(seg.clone(), Some(ex.clone()))]).unwrap().scratch(&scratch.0);
            assert_eq!(m.write_to(&mut Full { left, got: 0 }).unwrap_err().kind(), io::ErrorKind::StorageFull, "merge {left}");
            assert!(scratch.is_empty());
            if left < 1000 {
                assert_eq!(ex.write_to(&mut Full { left, got: 0 }).unwrap_err().kind(), io::ErrorKind::StorageFull, "exclusion {left}");
            }
        }
    }
}

mod panics {
    use super::*;
    use std::ops::RangeInclusive;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    struct Bad(u32);
    impl Visibility for Bad {
        fn all_visible(&mut self, _: RangeInclusive<u64>) -> bool {
            if self.0 == 0 {
                panic!("host error in all_visible");
            }
            false
        }
        fn count_visible(&mut self, _: &[u64]) -> io::Result<u64> {
            panic!("host error in count_visible")
        }
    }

    #[test]
    fn host_closures() {
        let docs = oracle::corpus(3000, 109, 30);
        let c = Corpus::new("", &docs, 2, |i| i as u64, |_| false);
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t2".into())]);
        let s = c.search(&q);
        let want = (s.top_k(10).unwrap(), s.count(&mut AllVisible).unwrap());
        assert!(catch_unwind(AssertUnwindSafe(|| s.count(&mut Bad(0)))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| s.count(&mut Bad(1)))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| s.for_each(|_| panic!("host error in f")))).is_err());
        let loud = c.search(&q).interrupt(|| panic!("host error in interrupt"));
        assert!(catch_unwind(AssertUnwindSafe(|| loud.top_k(10))).is_err());
        assert_eq!((s.top_k(10).unwrap(), s.count(&mut AllVisible).unwrap()), want);
    }
}

mod errors {
    use super::*;

    #[test]
    fn kinds() {
        let docs = oracle::corpus(200, 113, 10);
        let pos = segment("", &docs, |i| i as u64);
        let mut b = builder("", false);
        b.add(1, "t1 t2").unwrap();
        let nopos = b.finish().unwrap();
        let search = |segs: Vec<Segment>, q: Query| Search::new(segs.into_iter().map(|s| Part::new(s, None)).collect(), q).err().map(|e| e.kind());
        let ws = Analyzer::whitespace();
        assert_eq!(Query::parse_tin(&ws, "a AND").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(search(vec![pos.clone()], Query::Not(Box::new(Query::Term("t1".into())))), Some(io::ErrorKind::InvalidInput));
        assert_eq!(search(vec![nopos], Query::Phrase(vec!["t1".into(), "t2".into()])), Some(io::ErrorKind::Unsupported));
        let mut o = BuildOptions::default();
        o.params = Params { k1: 2.0, b: 0.3 };
        let mut other = Builder::new(o).unwrap();
        other.add(5, "t1").unwrap();
        assert_eq!(search(vec![pos, other.finish().unwrap()], Query::Term("t1".into())), Some(io::ErrorKind::InvalidInput));
        let mut bad = BuildOptions::default();
        bad.params = Params { k1: -1.0, b: 0.5 };
        assert_eq!(Builder::new(bad).err().unwrap().kind(), io::ErrorKind::InvalidInput);
        assert_eq!("standard case=nope".parse::<Analyzer>().unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(reopen(b"not a segment, padded to 8..").err().unwrap().kind(), io::ErrorKind::InvalidData);
    }
}

mod review_fixes {
    use super::*;
    use std::collections::HashSet;
    use std::ops::RangeInclusive;

    /// A closure that says true on its `n`th call only: an edge-triggered host flag.
    fn once(n: usize) -> impl Fn() -> bool + Send + Sync + 'static {
        let calls = AtomicUsize::new(0);
        move || calls.fetch_add(1, Ordering::Relaxed) + 1 == n
    }

    #[test]
    fn interrupt_that_fires_once_is_never_partial() {
        let docs = oracle::corpus(30000, 131, 40);
        let c = Corpus::new("", &docs, 3, |i| i as u64, |_| false);
        let q = Query::Or(vec![Query::Term("t0".into()), Query::Term("t1".into()), Query::Term("t5".into())]);
        let full = (c.search(&q).top_k(10).unwrap(), c.search(&q).count(&mut AllVisible).unwrap());
        for n in 1..8 {
            match c.search(&q).interrupt(once(n)).top_k(10) {
                Ok(got) => assert_eq!(got, full.0, "top_k, fired on call {n}"),
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::Interrupted),
            }
            match c.search(&q).interrupt(once(n)).count(&mut AllVisible) {
                Ok(got) => assert_eq!(got, full.1, "count, fired on call {n}"),
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::Interrupted),
            }
            let mut seen = 0u64;
            match c.search(&q).interrupt(once(n)).for_each(|_| {
                seen += 1;
                std::ops::ControlFlow::Continue(())
            }) {
                Ok(()) => assert_eq!(seen, full.1, "for_each, fired on call {n}"),
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::Interrupted),
            }
        }
    }

    #[test]
    fn threaded_merge_with_panicking_interrupt_unwinds() {
        let c = Corpus::new("", &oracle::corpus(20000, 137, 40), 3, |i| i as u64, |_| false);
        let parts = c.parts.clone();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let scratch = Scratch::new("panicky");
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Merge::new(parts).unwrap().threads(4).scratch(&scratch.0).interrupt(|| panic!("host error in interrupt")).write_to(&mut Vec::new())
            }));
            let _ = send.send((r.is_err(), scratch.is_empty()));
        });
        let (panicked, empty) = recv.recv_timeout(std::time::Duration::from_secs(60)).expect("the merge hung");
        assert!(panicked && empty);
    }

    #[test]
    fn memory_budget_needs_scratch() {
        let c = Corpus::new("", &oracle::corpus(500, 139, 20), 2, |i| i as u64, |_| false);
        let e = Merge::new(c.parts.clone()).unwrap().memory(usize::MAX).write_to(&mut Vec::new()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(Merge::new(c.parts.clone()).unwrap().write_to(&mut Vec::new()).is_ok(), "no budget, no scratch: fine");
    }

    /// Records each range it is asked about; says false to every one.
    struct Asks(Vec<RangeInclusive<u64>>);
    impl Visibility for Asks {
        fn all_visible(&mut self, r: RangeInclusive<u64>) -> bool {
            self.0.push(r);
            false
        }
        fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
            Ok(ids.len() as u64)
        }
    }

    #[test]
    fn count_ranges_end_at_matching_rows() {
        let docs = oracle::corpus(20000, 149, 60);
        for tuning in TUNINGS {
            let c = Corpus::new(tuning, &docs, 2, |i| ((i as u64 / 100) << 16) | (i as u64 % 100), |_| false);
            let q = Query::And(vec![Query::Term("t3".into()), Query::Term("t7".into())]);
            let matching: HashSet<u64> = c.oracle(&q).into_iter().map(|w| w.0).collect();
            let mut asks = Asks(Vec::new());
            assert_eq!(c.search(&q).count(&mut asks).unwrap(), matching.len() as u64);
            assert!(!asks.0.is_empty());
            for r in &asks.0 {
                assert!(matching.contains(r.start()) && matching.contains(r.end()), "{tuning}: {r:?} ends at a row that doesn't match");
            }
        }
    }
}
