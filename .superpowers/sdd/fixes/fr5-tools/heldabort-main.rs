//! fixes-fr5 Minor 2: a highlight held to its budget and refused there, in a host built with
//! whatever panic strategy cargo gives it (CARGO_PROFILE_RELEASE_PANIC). The value has 2,000
//! distinct words; the budget is a byte under the least that admits it all, so the value is held
//! to fewer tokens than it has and its placement is refused at the token past its most. Exits 0
//! only if that refusal comes back as QuotaExceeded and the least budget admits the value.
use bitbm25::{Analyzer, Budget, Downstream, Highlighter, PositionGaps, Query, TextValue, TinqlOptions};

fn main() {
    println!("panic strategy: {}", if cfg!(panic = "abort") { "abort" } else { "unwind" });
    let a = Analyzer::whitespace();
    let text: String = (0..2000).map(|i| format!("w{i:05} ")).collect();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "w00001", &TinqlOptions::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let value = TextValue::One(&text);
    let within = |bytes: u64| hl.highlights_within(&a, PositionGaps::Collapse, value, false, &Budget { bytes, then: Downstream::default() });
    let (mut lo, mut hi) = (0, hl.bound(&a, &value, false, &Downstream::default()));
    assert!(within(hi).is_ok(), "admitted within its bound");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if within(mid).is_ok() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    println!("least budget that admits the value: {hi} bytes; held to {lo}");
    match within(lo) {
        Err(e) if e.kind() == std::io::ErrorKind::QuotaExceeded => println!("held to {lo} bytes: refused with {e:?}"),
        other => {
            println!("held to {lo} bytes: not refused with QuotaExceeded: {:?}", other.map(|h| h.marks.len()));
            std::process::exit(1);
        }
    }
    println!("ok");
}
