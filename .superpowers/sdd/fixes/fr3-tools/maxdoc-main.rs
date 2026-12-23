//! fixes-fr3: the largest English document (the pgrx test's paragraph repeated) that a budget
//! admits, for a highlight (marks, pg's `highlight` costs: 3 bytes a byte fixed) and a snippet
//! (tokens and mark terms, pg's `snippet` costs), under the default 1 GB and the analyzer pg's
//! defaults give (`standard case=fold accents=fold maxtoken=256`); and its heap as counted.
use bitbm25::{Analyzer, Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
fn main() {
    let para = "The river runs past the old mill and under the stone bridge, where children stop to watch the boats go by. In the spring the water rises over the banks, and the farmers move their sheep to the higher fields until it falls again. Nobody remembers who built the bridge, but every winter someone climbs down to clear the ice from its arches before the river freezes. ";
    let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "river", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let limit = 1u64 << 30;
    let frag = std::mem::size_of::<bitbm25::Fragment>() as u64;
    let snippet = Downstream { fixed: 1024, per_token: 3 * 16, per_mark: 24 + 8 + 8 + 3 * 24 + 24 + 3 * frag + 8, per_term: 3 * 24 + std::mem::size_of::<Query>() as u64 + 24 + 4 * 40 + 512, per_term_byte: 8 };
    for (what, with_tokens) in [("highlight", false), ("snippet", true)] {
        let then = |bytes: usize| if with_tokens { snippet } else { Downstream { fixed: 3 * bytes as u64 + 2 * 5 + 56 + 64, per_mark: 3 * (std::mem::size_of::<bitbm25::Mark>() as u64 + 4) + 3 * 7, ..Downstream::default() } };
        let fits = |n: usize| {
            let doc = para.repeat(n);
            let b = Budget { bytes: limit, then: then(doc.len()) };
            let worst = hl.bound(&a, &TextValue::One(&doc), with_tokens, &b.then);
            hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(&doc), with_tokens, &b).map(|h| (doc.len(), worst, h.heap))
        };
        let (mut lo, mut hi) = (1usize, 100_000usize);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if fits(mid).is_ok() { lo = mid } else { hi = mid - 1 }
        }
        let (bytes, worst, heap) = fits(lo).unwrap();
        println!("{what}: largest admitted {bytes} bytes ({:.1} MB), worst-case bound {worst} ({:.0} B/byte), heap counted {heap} ({:.0} B/byte)", bytes as f64 / 1e6, worst as f64 / bytes as f64, heap as f64 / bytes as f64);
        let (bytes, worst, heap) = fits(9116).unwrap();
        println!("{what}: the 3.3 MB document, {bytes} bytes: worst-case bound {worst} ({:.0} B/byte), heap counted {heap} ({:.0} B/byte)", worst as f64 / bytes as f64, heap as f64 / bytes as f64);
    }
}
