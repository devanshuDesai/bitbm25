//! fixes-fr3 Minor 2: the engine's share of a bound snippet of a short title, per call, through
//! FieldHighlighter::highlights_within as pg calls it: titles of varied lengths (ht's and jv's: 2
//! to 41 words, 10 to 200 bytes, 'apple' first) and 8-word titles (mixed case 2's), analyzed,
//! marked, scored with a df, cut into fragments and the best rendered; 20 passes after a warm-up;
//! instructions retired by the process (proc_pid_rusage), divided by the calls.
use bitbm25::{Analyzer, Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, TextValue};
extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0);
    b[2 + 29]
}
fn main() {
    let varied: Vec<String> = (1..=1600u64).map(|g| (1..=2 + (g * 37) % 40).map(|i| if i == 1 { "apple".to_string() } else { format!("w{}", (g * 7 + i * 13) % 997) }).collect::<Vec<_>>().join(" ")).collect();
    let eight: Vec<String> = (1..=2000u64)
        .map(|g| (1..=8u64).map(|i| if (g + i) % 10 == 0 { "apple".to_string() } else { format!("w{}", (g * 7 + i * 13) % 997) }).collect::<Vec<_>>().join(" "))
        .filter(|t| t.contains("apple"))
        .collect();
    let (lo, hi) = (varied.iter().map(String::len).min().unwrap(), varied.iter().map(String::len).max().unwrap());
    let lengths = varied.iter().map(String::len).collect::<std::collections::BTreeSet<_>>().len();
    let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
    let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), "apple", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let then = Downstream { fixed: 1024, per_token: 48, per_mark: 300, per_term: 900, per_term_byte: 8 };
    let budget = Budget { bytes: 1 << 30, then };
    for (what, ts) in [(format!("varied ({lo} to {hi} bytes, {lengths} lengths)"), &varied), ("8-word".to_string(), &eight)] {
        let fh = FieldHighlighter::new(hl.clone(), a.clone(), PositionGaps::default());
        let mut n = 0usize;
        let mut run = || {
            for t in ts.iter() {
                let h = fh.highlights_within(TextValue::One(t), true, &budget).unwrap();
                let marks = bitbm25::mark_scores(&h, Some(&|_t: &str| 1600)).unwrap();
                let f = bitbm25::fragments(h.tokens.iter().map(|(_, r)| r.clone()), &marks, 30).unwrap();
                let best = bitbm25::best_fragment(&f).unwrap();
                n += bitbm25::fragment_html(&t[..h.read_bytes], best, "<b>", "</b>").unwrap().len();
            }
        };
        run();
        let i0 = instructions();
        for _ in 0..20 {
            run();
        }
        println!("{what}: {} instructions a call ({} calls, output {n})", (instructions() - i0) / (20 * ts.len() as u64), ts.len());
    }
}
