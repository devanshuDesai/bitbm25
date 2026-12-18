//! Allocation bounds of the engine contract, under a counting global allocator. Its own test binary,
//! and its tests run one at a time, so nothing else allocates while one measures.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use bitbm25::{oracle, Analyzer, BuildOptions, Builder, Merge, Part};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0); // allocation calls (a realloc is one)
static SERIAL: Mutex<()> = Mutex::new(());

// SAFETY: forwards to System, counting bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            ALLOCS.fetch_add(1, Relaxed);
            let now = LIVE.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
}

#[global_allocator]
static A: Counting = Counting;

fn builder() -> Builder {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = true;
    Builder::new(o).unwrap()
}

#[test]
fn builder_memory_bytes_tracks_heap() {
    let _one = SERIAL.lock().unwrap();
    let docs = oracle::corpus(20000, 3, 60);
    let before = LIVE.load(Relaxed);
    let mut b = builder();
    let mut last = 0;
    for (i, d) in docs.iter().enumerate() {
        b.add(i as u64, d).unwrap();
        if i % 1000 == 999 {
            let (est, heap) = (b.memory_bytes(), LIVE.load(Relaxed) - before);
            assert!(est >= last, "memory_bytes went down: {last} to {est}");
            assert!(est * 2 >= heap && est <= heap * 2, "row {i}: memory_bytes {est}, heap {heap}");
            last = est;
        }
    }
}

/// Covered column values count too: a row of short text and a 200-byte keyword holds mostly the
/// keyword (a host cutting segments by `memory_bytes` would otherwise overrun its bound).
#[test]
fn builder_memory_bytes_counts_columns() {
    use bitbm25::{ColumnKind, ColumnSpec, FieldSpec, Schema, SchemaId, TextValue, Value};
    let _one = SERIAL.lock().unwrap();
    let mut o = BuildOptions::default();
    o.schema = Some(Schema::new(SchemaId { base: 1, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
    let before = LIVE.load(Relaxed);
    let mut b = Builder::new(o).unwrap();
    for i in 0..20_000u64 {
        let key = format!("{i:0>200}");
        b.add_row(i, &[Some(TextValue::One("w"))], &[Value::Keyword(key.as_bytes().into())]).unwrap();
        if i % 1000 == 999 {
            let (est, heap) = (b.memory_bytes(), LIVE.load(Relaxed) - before);
            assert!(est * 2 >= heap && est <= heap * 2, "row {i}: memory_bytes {est}, heap {heap}");
        }
    }
}

#[test]
fn clone_is_cheap() {
    let _one = SERIAL.lock().unwrap();
    let mut b = builder();
    for (i, d) in oracle::corpus(50000, 5, 20).iter().enumerate() {
        b.add(i as u64, d).unwrap();
    }
    let seg = b.finish().unwrap();
    let before = LIVE.load(Relaxed);
    let copies: Vec<_> = (0..100).map(|_| seg.clone()).collect();
    let grew = LIVE.load(Relaxed) - before;
    assert!(grew <= 100 * 8 + 64, "100 clones allocated {grew} bytes"); // the Vec of them, nothing per clone
    drop(copies);
}

#[test]
fn merge_heap_within_budget() {
    let _one = SERIAL.lock().unwrap();
    let parts: Vec<Part> = (0..3)
        .map(|p| {
            let mut b = builder();
            for (i, d) in oracle::corpus(15000, 7 + p, 50).iter().enumerate() {
                b.add(p * 100_000 + i as u64, d).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        })
        .collect();
    let dir = std::env::temp_dir().join(format!("bitbm25-memory-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for threads in [1, 4] {
    let need = Merge::new(parts.clone()).unwrap().threads(threads).memory_needed();
    for budget in [need, need * 4] {
        let m = Merge::new(parts.clone()).unwrap().threads(threads).memory(budget).scratch(&dir);
        let mut out = std::io::sink();
        let base = LIVE.load(Relaxed);
        PEAK.store(base, Relaxed);
        m.write_to(&mut out).unwrap();
        let peak = PEAK.load(Relaxed) - base;
        assert!(peak <= budget.max(need), "{threads} threads: peak {peak} over budget {budget} (needed {need})");
    }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A leaf's TINQL parses with a few allocations a word (its token, its text, its term): every scan
/// start parses its leaves, and every plan's estimate parses those its cache hasn't seen.
#[test]
fn tinql_leaf_parse_allocates_a_few_times_a_word() {
    use bitbm25::{PositionGaps, Query, TinqlOptions};
    let _one = SERIAL.lock().unwrap();
    let (a, o) = (Analyzer::whitespace(), TinqlOptions::default());
    for (text, words) in [("w1", 1), ("w25 w258 w26", 3), ("w232 OR w26737 OR w504 OR w52 OR w8191", 5)] {
        let parse = || Query::parse_tin_leaf(&a, PositionGaps::Collapse, text, &o).unwrap();
        drop(parse()); // (what is set up once, before counting)
        let before = ALLOCS.load(Relaxed);
        let q = parse();
        let n = ALLOCS.load(Relaxed) - before;
        drop(q);
        assert!(n <= 4 * words + 2, "{text:?}: {n} allocations for {words} words");
    }
}

/// F6: the heap a highlight holds at its peak, and after, per byte of the document, outside palloc
/// and `work_mem`: for English-like text, and for one-letter tokens (a token every two bytes, a
/// mark every few), which hold the most tokens and marks a byte. Each ceiling is the figure the
/// highlight reached (fixes-fr1, after the term-numbered rework), rounded up to the next whole
/// multiple, the slack this test always had. Before the rework English measured 24.4x at its
/// peak and 13.9x held, under ceilings of 25x and 14x, and one-letter tokens 68.0x and 40.0x.
#[test]
fn highlight_heap_per_document_byte() {
    use bitbm25::{Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap();
    let mut r = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r
    };
    let words = ["apple", "banana", "the", "of", "running", "quickly", "house", "pie", "grower", "season", "and", "a"];
    let mut english = String::new();
    while english.len() < 1 << 20 {
        let r = next();
        let w = words[(r % words.len() as u64) as usize];
        if r % 7 == 0 { english.push_str(&format!("{w}{} ", r % 5000)) } else { english.push_str(w); english.push(' ') }
    }
    let mut short = String::new();
    while short.len() < 1 << 20 {
        short.push((b'a' + (next() % 5) as u8) as char);
        short.push(' ');
    }
    // (document, query, peak and held ceilings, per byte)
    let cases = [("english", &english, "apple OR \"the house\"", 14, 6), ("one-letter", &short, "a OR \"b c\"", 41, 25)];
    for (name, doc, query, peak_x, held_x) in cases {
        for form in ["standard", "standard stem=english", "whitespace"] {
            let a: Analyzer = form.parse().unwrap();
            let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, query, &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let before = LIVE.load(Relaxed);
            PEAK.store(before, Relaxed);
            let h = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(doc)).unwrap();
            let (peak, held) = (PEAK.load(Relaxed) - before, LIVE.load(Relaxed) - before);
            eprintln!("{name} {form}: {} bytes, {} tokens, {} marks: peak {peak} ({:.1}x), held {held} ({:.1}x)", doc.len(), h.tokens.len(), h.marks.len(), peak as f64 / doc.len() as f64, held as f64 / doc.len() as f64);
            assert!(peak <= peak_x * doc.len() && held <= held_x * doc.len(), "{name} {form}: peak {peak} ({:.1}x), held {held} ({:.1}x) for {} bytes", peak as f64 / doc.len() as f64, held as f64 / doc.len() as f64, doc.len());
            // the marks alone, without the tokens no fragment is cut from (highlight,
            // highlight_ansi, highlight_info): the same marks, in no more heap
            let before = LIVE.load(Relaxed);
            PEAK.store(before, Relaxed);
            let m = hl.marks(&a, PositionGaps::Collapse, TextValue::One(doc)).unwrap();
            let (mpeak, mheld) = (PEAK.load(Relaxed) - before, LIVE.load(Relaxed) - before);
            eprintln!("{name} {form}, marks alone: peak {mpeak} ({:.1}x), held {mheld} ({:.1}x)", mpeak as f64 / doc.len() as f64, mheld as f64 / doc.len() as f64);
            assert!(m.tokens.is_empty() && m.marks == h.marks && m.parts == h.parts, "{name} {form}: the marks alone differ");
            assert!(mpeak <= peak && mheld <= held, "{name} {form}: the marks alone took peak {mpeak}, held {mheld}");
        }
    }
}
