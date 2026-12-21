//! fixes-fr6 M2, until phase 2's scan proves each mode's ratio: a highlight under `convert=`
//! counts its conversion's length before its bound, and that count polls its host's stop
//! (`Budget::stop`) before each OpenCC chunk, so a cancel waits for one chunk, not the value.
#![cfg(feature = "chinese-convert")]

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use bitbm25::{Analyzer, Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};

static POLLS: AtomicUsize = AtomicUsize::new(0);

/// A stop that counts its polls and never says so.
fn counted() -> bool {
    POLLS.fetch_add(1, Relaxed);
    false
}

/// A stop that says so at its second poll.
fn at_second() -> bool {
    POLLS.fetch_add(1, Relaxed) >= 1
}

#[test]
fn a_conversions_count_polls_once_a_chunk() {
    let a: Analyzer = "chinese_compatible convert=t2s".parse().unwrap();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "汉", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    // 48,000 bytes with no whitespace or punctuation to cut at: chunks of under 4,000 bytes
    let text = "漢字簡體與繁體字".repeat(2000);
    let value = TextValue::One(&text);
    POLLS.store(0, Relaxed);
    let whole = hl.highlights_within(&a, PositionGaps::Collapse, value, true, &Budget { bytes: u64::MAX, then: Downstream::default(), stop: counted });
    let polls = POLLS.load(Relaxed);
    assert!(whole.is_ok(), "{:?}", whole.err());
    assert!(polls >= text.len() / 4000, "{polls} polls over {} bytes", text.len());
    POLLS.store(0, Relaxed);
    let stopped = hl.highlights_within(&a, PositionGaps::Collapse, value, true, &Budget { bytes: u64::MAX, then: Downstream::default(), stop: at_second });
    assert_eq!(stopped.map(|_| ()).map_err(|e| e.kind()), Err(std::io::ErrorKind::Interrupted));
    assert_eq!(POLLS.load(Relaxed), 2, "stopped at its second poll, before the second chunk");
}
