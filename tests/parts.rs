//! fixes-fr6 M3: a highlighter numbers its query parts once, when it is prepared, and reads a
//! part's number by its place in every row: no part is rendered, copied or searched for per row.
//! Its own test binary, under a counting global allocator; its tests run one at a time, and the
//! counter is the calling thread's (fixes-fr8 item 10: libtest's own threads allocate meanwhile).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bitbm25::{Analyzer, Budget, Highlighter, PositionGaps, Query, TextValue};

struct Counting;
thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) }; // allocation calls (a realloc is one)
}
static SERIAL: Mutex<()> = Mutex::new(()); // taken poisoned too: a failed test leaves the other its own verdict

// SAFETY: forwards to System, counting calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.set(ALLOCS.get() + 1);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        ALLOCS.set(ALLOCS.get() + 1);
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// The OR of `n` copies of `term`.
fn copies(term: &str, n: usize) -> Query {
    Query::Or((0..n).map(|_| Query::Term(term.into())).collect())
}

/// A highlight of a row the query doesn't match walks every part node and numbers it, marking
/// nothing. The walk rendered or copied each node's text and searched the parts for it: a query of
/// 256 copies of one term made 255 allocations more a row than a query of one. Numbered once, the
/// two make the same.
#[test]
fn a_row_numbers_its_parts_without_copying_them() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a: Analyzer = "whitespace".parse().unwrap();
    let allocs = |q: Query| {
        let hl = Highlighter::new(&[q]).unwrap();
        let row = || hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One("a b c"), false, &Budget::NONE).unwrap();
        row(); // the analyzer's lent buffers grown
        let before = ALLOCS.get();
        let h = row();
        let n = ALLOCS.get() - before;
        assert!(h.marks.is_empty() && h.parts == ["zzz"], "{:?}", h.parts);
        n
    };
    let (one, many) = (allocs(copies("zzz", 1)), allocs(copies("zzz", 256)));
    assert!(many <= one + 4, "a row of 256 copies of a part made {many} allocations; of one, {one}");
}

/// Preparing a highlighter and highlighting a row with P distinct parts took P^2 / 2 text
/// comparisons twice (the shape's numbering and the walk's). Wall time (the fastest of five
/// runs): 4P parts within 8 times P's, where a quadratic pass takes about 16 times and a linear
/// one about 4. A timing test: phase 2 runs it on a quiet machine.
#[test]
fn many_distinct_parts_number_in_linear_time() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a: Analyzer = "whitespace".parse().unwrap();
    let time = |p: usize| {
        let q = Query::Or((0..p).flat_map(|i| [Query::Term(format!("w{i}")), Query::Phrase(vec![format!("w{i}"), format!("x{i}")])]).collect());
        (0..5)
            .map(|_| {
                let start = Instant::now();
                let hl = Highlighter::new(std::slice::from_ref(&q)).unwrap();
                // a row the query doesn't match: the walk only numbers the parts
                let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One("a b c"), false, &Budget::NONE).unwrap();
                let took = start.elapsed();
                assert_eq!(h.parts.len(), 2 * p);
                took
            })
            .min()
            .unwrap_or(Duration::ZERO)
    };
    let (small, large) = (time(2048), time(8192));
    assert!(large < small * 8, "{} parts took {large:?}; {} took {small:?}", 2 * 8192, 2 * 2048);
}
