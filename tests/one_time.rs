//! What a highlight builds once (fixes-fr8): state of a fixed size, outside
//! `bitbm25.highlight_memory_limit`, and no part of a later call's peak. Each test runs in a
//! process of its own, so what it measures is a first use; its own test binary, under a counting
//! global allocator whose counters are the calling thread's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

/// Where a thread's live bytes start: a thread that frees what another allocated stays above zero.
const START: usize = 1 << 40;

// const-initialized and with no destructor, so the allocator allocates nothing to reach them
thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(START) };
    static PEAK: Cell<usize> = const { Cell::new(START) };
}

// SAFETY: forwards to System, counting bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.set(LIVE.get() + l.size());
            PEAK.set(PEAK.get().max(LIVE.get()));
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.set(LIVE.get() - l.size());
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Runs `body`, the test `name`'s, in a process of its own: this binary again, for that test alone.
fn alone(name: &str, body: impl FnOnce()) {
    const CHILD: &str = "BITBM25_ONE_TIME";
    if std::env::var_os(CHILD).is_some() {
        return body();
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", name, "--nocapture", "--test-threads=1"]).env(CHILD, "1").output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("{said}");
    assert!(out.status.success() && said.contains("1 passed"), "{name}, alone:\n{said}");
}

/// fixes-fr8 item 1 (C2 of the fifth re-check): the first text Jieba's HMM cut in a backend
/// compiled the one regular expression it matches with, whose compiler holds a map of 320,000
/// bytes for a moment, inside that call: `x` loads the dictionary and never reaches the HMM, and
/// `zz` does. Within 64 KiB, each call after the thread's first use of Jieba peaks within the heap
/// it reports: `zz`, and a number, a percentage and punctuation, which take the regular expression
/// through its other states. On a second thread too, as a library's caller may have.
#[cfg(feature = "jieba")]
#[test]
fn jieba_compiles_nothing_in_a_later_call() {
    alone("jieba_compiles_nothing_in_a_later_call", || {
        use bitbm25::{Analyzer, Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
        let calls = |form: &str| {
            let a: Analyzer = form.parse().unwrap();
            // loads the dictionary on the process's first thread, and is the first use on another
            let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "x", &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let mut wrong = Vec::new();
            for text in ["zz", "a1", "z9.5%", "a.b", "\u{3400}a5\u{20000}7%", "x+y#z&1_2-3"] {
                let budget = Budget { bytes: 64 << 10, then: Downstream::default() };
                let before = LIVE.get();
                PEAK.set(before);
                let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(text), false, &budget);
                let peak = (PEAK.get() - before) as u64;
                eprintln!("{form}, {text:?}: peak {peak}, {:?}", h.as_ref().map(|h| h.heap));
                if !h.as_ref().is_ok_and(|h| peak <= h.heap && h.heap <= budget.bytes) {
                    wrong.push(format!("{form}, {text:?}: peak {peak}, {:?} of {}", h.map(|h| h.heap), budget.bytes));
                }
            }
            wrong
        };
        let mut wrong = calls("jieba search_mode=off");
        for form in ["jieba search_mode=off", "jieba"] {
            let another = std::thread::spawn(move || calls(form)).join().unwrap();
            wrong.extend(another.into_iter().map(|w| format!("another thread: {w}")));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}

/// fixes-fr8 item 8: a `regex` tokenizer's search state is built at its first search and kept, so
/// it is outside every call, and only its expression sizes it. An expression that its lazy DFAs
/// can't run (`\\b` beside a character past ASCII) and that is too large for the backtracker keeps a
/// slot table of every state by every capture group, though a tokenizer takes whole matches: with
/// 1,000 groups, hundreds of megabytes. Its peak is within the bound the error page gives,
/// whatever the groups.
#[test]
fn regex_search_state_within_its_bound() {
    alone("regex_search_state_within_its_bound", || {
        let mut wrong = Vec::new();
        for (what, pattern) in [("1,000 groups", format!("{}|\\b\\w{{50}}\\b", "(a)".repeat(1000))), ("no group", format!("{}|\\b\\w{{50}}\\b", "a".repeat(1000)))] {
            let a: bitbm25::Analyzer = format!("regex regex={}", bitbm25::encode_analyzer_value(&pattern)).parse().unwrap();
            let text = "é b ".repeat(400);
            let before = LIVE.get();
            PEAK.set(before);
            a.for_each_token(&text, |_, _, _| {});
            let (peak, kept) = (PEAK.get() - before, LIVE.get() - before);
            eprintln!("{what}: a first search peaks at {peak} bytes, {kept} kept");
            if peak > REGEX_STATE {
                wrong.push(format!("{what}: a first search peaks at {peak} bytes, past {REGEX_STATE}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}

/// The most a `regex` tokenizer's search state takes, whatever its expression, as the error page
/// gives it (`analysis::words::Pattern::new` proves it).
const REGEX_STATE: usize = 160 << 20;
