//! fixes-fr4 item 3 (round 3 review's Minor 2): the largest English document (the pgrx test's
//! paragraph repeated) that the default 1 GB admits, for each of pg's highlight functions with its
//! own downstream costs (pg/src/functions.rs `cost::*`, copied here), with a sparse query (`river`:
//! 2 tokens of the paragraph's 67 marked) and a dense one (`the OR river OR bridge`: 16 of 67),
//! under the analyzer pg's defaults give (`standard case=fold accents=fold maxtoken=256`).
use bitbm25::{Analyzer, Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
use std::mem::size_of;

const MERGED: u64 = 3 * (size_of::<bitbm25::Mark>() as u64 + 4);

/// `cost::tags` for `<b>`, `</b>` (no `$`), one element.
fn tags(parts: (usize, usize, usize), bytes: usize) -> Downstream {
    let (parts, _, longest) = parts;
    let tags = 3 + 4;
    Downstream { fixed: 3 * bytes as u64 + 2 * longest as u64 + 56 + (parts / 8) as u64 + 64, per_mark: MERGED + 3 * tags, ..Downstream::default() }
}

/// `cost::ansi`.
fn ansi(bytes: usize, wraps: bool) -> Downstream {
    let b = bytes as u64;
    let wrap = if wraps { 3 * 16 * (b + 2) / 2 * 3 + 24 * (b + 1) / 2 + b / 2 + 256 } else { 0 };
    Downstream { fixed: b + wrap, per_mark: 3 * 16 + 2 * 24 + 9, ..Downstream::default() }
}

/// `cost::info`.
fn info(parts: (usize, usize, usize)) -> Downstream {
    let (parts, part_bytes, longest) = (parts.0 as u64, parts.1 as u64, parts.2 as u64);
    let value = size_of::<serde_json::Value>() as u64;
    let per_mark = MERGED + 5 * value + longest + 3 * (2 * 20 + 8 + 3 + 6 * longest);
    Downstream { fixed: 1024 + parts * (value + 3 * 8) + part_bytes * (1 + 18), per_mark, ..Downstream::default() }
}

/// `cost::snippet`.
fn snippet() -> Downstream {
    let fragment = size_of::<bitbm25::Fragment>() as u64;
    let per_mark = 24 + 8 + 8 + 3 * 24 + 24 + 3 * fragment + 8;
    let per_term = 3 * 24 + size_of::<Query>() as u64 + 24 + 4 * 40 + 512;
    Downstream { fixed: 1024, per_token: 3 * 16, per_mark, per_term, per_term_byte: 8 }
}

fn main() {
    let para = "The river runs past the old mill and under the stone bridge, where children stop to watch the boats go by. In the spring the water rises over the banks, and the farmers move their sheep to the higher fields until it falls again. Nobody remembers who built the bridge, but every winter someone climbs down to clear the ice from its arches before the river freezes. ";
    let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
    let limit = 1u64 << 30;
    println!("serde_json::Value {} bytes, Mark {} bytes", size_of::<serde_json::Value>(), size_of::<bitbm25::Mark>());
    for query in ["river", "the OR river OR bridge"] {
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, query, &Default::default()).unwrap().0;
        let hl = Highlighter::new(&[q]).unwrap();
        let parts = hl.parts_size();
        let one = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(para), false, &Budget::NONE).unwrap();
        let calls: [(&str, bool, &dyn Fn(usize) -> Downstream); 5] = [
            ("highlight", false, &|b| tags(parts, b)),
            ("highlight_ansi(body, 0)", false, &|b| ansi(b, false)),
            ("highlight_ansi(body, 80)", false, &|b| ansi(b, true)),
            ("highlight_info", false, &|_| info(parts)),
            ("snippet", true, &|_| snippet()),
        ];
        for (what, with_tokens, then) in calls {
            let fits = |n: usize| {
                let doc = para.repeat(n);
                let b = Budget { bytes: limit, then: then(doc.len()) };
                hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(&doc), with_tokens, &b).map(|h| (doc.len(), h.heap))
            };
            let (mut lo, mut hi) = (1usize, 100_000usize);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if fits(mid).is_ok() { lo = mid } else { hi = mid - 1 }
            }
            let (bytes, heap) = fits(lo).unwrap();
            println!("{query:?} ({} marks in the paragraph's tokens), {what}: largest admitted {bytes} bytes ({:.1} MB), heap counted {heap} ({:.0} B/byte)", one.marks.len(), bytes as f64 / 1e6, heap as f64 / bytes as f64);
        }
    }
}
