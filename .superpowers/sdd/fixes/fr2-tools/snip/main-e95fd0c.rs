//! e95fd0c's engine side of a bound snippet of 8-word titles, per call (mixed case 2)
use bitbm25::{Analyzer, Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, TextValue};
include!("../../snip-common.rs");
fn main() {
    let a: Analyzer = "standard".parse().unwrap();
    let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), "apple", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let fh = FieldHighlighter::new(hl.clone(), a.clone(), PositionGaps::default());
    let ts = titles();
    let then = Downstream { fixed: 1024, per_token: 48, per_mark: 300, per_term: 900, per_term_byte: 8 };
    let budget = Budget { bytes: 1 << 30, then };
    let mut n = 0usize;
    let mut run = |remembered: bool| -> usize {
        for t in &ts {
            let h = if remembered { fh.highlights_within(TextValue::One(t), true, &budget).unwrap() } else { hl.highlights(&a, PositionGaps::default(), TextValue::One(t)).unwrap() };
            let marks = bitbm25::mark_scores(&h, Some(&|_t: &str| 1600)).unwrap();
            let f = bitbm25::fragments(h.tokens.iter().map(|(_, r)| r.clone()), &marks, 30).unwrap();
            let best = bitbm25::best_fragment(&f).unwrap();
            n += bitbm25::fragment_html(&t[..h.read_bytes], best, "<b>", "</b>").unwrap().len();
        }
        n
    };
    for remembered in [true, false] {
        run(remembered);
        let i0 = instructions();
        for _ in 0..20 { run(remembered); }
        println!("new ({}): {} instructions a call ({} calls)", if remembered { "FieldHighlighter" } else { "Highlighter::highlights" }, (instructions() - i0) / (20 * ts.len() as u64), ts.len());
    }
}
