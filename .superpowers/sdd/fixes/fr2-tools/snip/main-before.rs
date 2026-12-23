//! a8f4bb2's engine side of a bound snippet of 8-word titles, per call (mixed case 2)
use bitbm25::{Analyzer, Highlighter, PositionGaps, TextValue};
include!("../../snip-common.rs");
fn main() {
    let a: Analyzer = "standard".parse().unwrap();
    let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), "apple", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let ts = titles();
    let mut n = 0usize;
    let mut run = || {
        for t in &ts {
            let h = hl.highlights(&a, PositionGaps::default(), TextValue::One(t)).unwrap();
            let marks = bitbm25::mark_scores(&h, Some(&|_t: &str| 1600)).unwrap();
            let f = bitbm25::fragments(h.tokens.iter().map(|(_, r)| r.clone()), &marks, 30).unwrap();
            let best = bitbm25::best_fragment(&f).unwrap();
            n += bitbm25::fragment_html(&t[..h.read_bytes], best, "<b>", "</b>").unwrap().len();
        }
    };
    run();
    let i0 = instructions();
    for _ in 0..20 { run(); }
    println!("old: {} instructions a call ({} calls, {n})", (instructions() - i0) / (20 * ts.len() as u64), ts.len());
}
