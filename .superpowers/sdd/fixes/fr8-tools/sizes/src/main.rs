//! fixes-fr8 item 8: the heap of what a highlight builds outside its limit, measured, each kind in
//! a process of its own (this program again, with the kind's number). A regex tokenizer's search
//! state and a query's regular expressions, ordinary and hostile, and what a call site prepares.
use bitbm25::{Analyzer, Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(1 << 40) };
    static PEAK: Cell<usize> = const { Cell::new(1 << 40) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.set(LIVE.get() + l.size());
        PEAK.set(PEAK.get().max(LIVE.get()));
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.set(LIVE.get() - l.size());
    }
}
#[global_allocator]
static A: Counting = Counting;

fn measured<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let before = LIVE.get();
    PEAK.set(before);
    let r = f();
    println!("{what}: peak {}, kept {}", PEAK.get() - before, LIVE.get() as i64 - before as i64);
    r
}

fn main() {
    let hostile = [
        ("words", r"\w+".to_string()),
        ("words between boundaries", r"\b\w+\b".to_string()),
        ("a date", r"\d{4}-\d{2}-\d{2}|[A-Z]{2,}\d*".to_string()),
        ("50 words long", r"\b\w{50}\b".to_string()),
        ("500 groups", format!(r"{}|\b\w{{50}}\b", "(a)".repeat(500))),
        ("empty alternatives", format!(r"\bzz\b|(?:(?:{}é){{8}})*", "|".repeat(1500))),
    ];
    if let Some(n) = std::env::args().nth(1) {
        let n: usize = n.parse().unwrap();
        let text = "é b naïve word 2026-12-23 ".repeat(40) + &"é".repeat(1000);
        if n < hostile.len() {
            let (what, p) = &hostile[n];
            let a: Analyzer = measured(&format!("tokenizer, {what}: compiled"), || format!("regex regex={}", bitbm25::encode_analyzer_value(p)).parse().unwrap());
            measured(&format!("tokenizer, {what}: first text"), || a.for_each_token(&text, |_, _, _| {}));
            measured(&format!("tokenizer, {what}: again"), || a.for_each_token(&text, |_, _, _| {}));
        } else if n < 2 * hostile.len() {
            let (what, p) = &hostile[n - hostile.len()];
            let a: Analyzer = "whitespace".parse().unwrap();
            let hl = measured(&format!("query, {what}: prepared"), || Highlighter::new(&[Query::Regex(p.clone())]));
            let Ok(hl) = hl else { return println!("query, {what}: refused") };
            let before = LIVE.get();
            PEAK.set(before);
            let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(&text), false, &Budget::NONE).unwrap();
            println!("query, {what}: a call peaks at {}, its heap by the bound {} ({} marks)", PEAK.get() - before, h.heap, h.marks.len());
        } else {
            let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
            println!("a field highlighter: {} bytes", std::mem::size_of::<FieldHighlighter>());
            for q in ["apple", "apple OR pear OR plum", "\"the quick brown fox\"", "a NEAR/3 b", "appl* OR pear~1", "MATCHES appl.*"] {
                measured(&format!("site, {q} ({} bytes)", q.len()), || {
                    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, q, &Default::default()).unwrap().0;
                    FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), a.clone(), PositionGaps::Collapse)
                });
            }
            let words: Vec<String> = (0..1000).map(|i| format!("w{i}")).collect();
            for (what, q) in [("1,000 words", words.join(" OR ")), ("a phrase of 1,000", format!("\"{}\"", words.join(" ")))] {
                let b = q.len();
                measured(&format!("site, {what} ({b} bytes)"), || {
                    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, &q, &Default::default()).unwrap().0;
                    FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), a.clone(), PositionGaps::Collapse)
                });
            }
            let _ = Downstream::default();
        }
        return;
    }
    for n in 0..=2 * hostile.len() {
        let out = std::process::Command::new(std::env::current_exe().unwrap()).arg(n.to_string()).output().unwrap();
        print!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}
