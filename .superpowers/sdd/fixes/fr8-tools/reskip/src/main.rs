//! fixes-fr8 item 1: what Jieba's one regular expression (jieba-rs 0.10.3 src/hmm.rs:11-13,
//! `RE_SKIP`) holds: the bytes its compiler peaks at and keeps, and what its searches add. Its lazy
//! DFAs' states are found by breadth: every text of up to L characters over the characters Jieba
//! hands it (lib.rs `is_han_default` without hmm.rs `is_hmm_han`), one of each kind; a length that
//! adds no allocation after the ones before it shows that no longer text adds one (a state is
//! reached by a text's prefix, or by a match's suffix). Then every such character in every context
//! of up to 2 kinds. Prints a short text that leaves nothing to add.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(1 << 40) };
    static PEAK: Cell<usize> = const { Cell::new(1 << 40) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        ALLOCS.set(ALLOCS.get() + 1);
        LIVE.set(LIVE.get() + l.size());
        PEAK.set(PEAK.get().max(LIVE.get()));
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.set(LIVE.get() - l.size());
    }
}
#[global_allocator]
static A: Counting = Counting;

const RE: &str = r"([a-zA-Z0-9]+(?:.\d+)?%?)";

fn han_default(c: char) -> bool {
    let cjk = matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{2A6DF}' | '\u{2A700}'..='\u{2B73F}' | '\u{2B740}'..='\u{2B81F}' | '\u{2B820}'..='\u{2CEAF}' | '\u{2CEB0}'..='\u{2EBEF}' | '\u{2F800}'..='\u{2FA1F}');
    (cjk || c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '&' | '.' | '_' | '%' | '-')) && !matches!(c, '\u{4E00}'..='\u{9FD5}')
}

/// The allocations of one pass over `text`, as Jieba makes it.
fn pass(re: &regex::Regex, text: &str) -> usize {
    let a = ALLOCS.get();
    std::hint::black_box(re.find_iter(text).count());
    ALLOCS.get() - a
}

fn main() {
    let (l0, _) = (LIVE.get(), PEAK.set(LIVE.get()));
    let re = regex::Regex::new(RE).unwrap();
    println!("compiled: peak {} bytes, kept {}", PEAK.get() - l0, LIVE.get() - l0);
    PEAK.set(LIVE.get());
    let base = LIVE.get();
    pass(&re, "zz");
    println!("first search (\"zz\"): peak {} more, kept {} more", PEAK.get() - base, LIVE.get() - base);
    let kinds: Vec<char> = vec!['a', 'Z', '0', '9', '.', '%', '+', '#', '&', '_', '-', '\u{3400}', '\u{4DBF}', '\u{9FD6}', '\u{F900}', '\u{FAFF}', '\u{20000}', '\u{2A6DF}', '\u{2B820}', '\u{2EBEF}', '\u{2F800}', '\u{2FA1F}'];
    assert!(kinds.iter().all(|&c| han_default(c)));
    let mut grew = Vec::new();
    let mut texts = vec![String::new()];
    let depth: usize = std::env::args().nth(1).map_or(5, |a| a.parse().unwrap());
    for len in 1..=depth {
        let (mut next, mut n) = (Vec::new(), 0);
        for t in &texts {
            for &c in &kinds {
                let mut u = t.clone();
                u.push(c);
                if pass(&re, &u) > 0 {
                    n += 1;
                    grew.push(u.clone());
                }
                if len < depth {
                    next.push(u);
                }
            }
        }
        println!("texts of {len} characters: {} tried, {n} added to the cache", texts.len() * kinds.len());
        texts = next;
    }
    let mut n = 0;
    let all: Vec<char> = (0..=0x10ffffu32).filter_map(char::from_u32).filter(|&c| han_default(c)).collect();
    let mut contexts = vec![String::new()];
    contexts.extend(kinds.iter().map(|c| c.to_string()));
    contexts.extend(kinds.iter().flat_map(|a| kinds.iter().map(move |b| format!("{a}{b}"))));
    for t in &contexts {
        for &c in &all {
            for end in ["", "5", "%", "5%"] {
                let u = format!("{t}{c}{end}");
                if pass(&re, &u) > 0 {
                    n += 1;
                    grew.push(u);
                }
            }
        }
    }
    println!("each of the {} characters Jieba hands it, in {} contexts: {n} added to the cache", all.len(), contexts.len());
    println!("after every text: kept {} more than compiled", LIVE.get() - base);
    println!("texts that added: {grew:?}");
    // the shortest joined text that leaves nothing to add, on a fresh copy each time
    let covers = |warm: &str| {
        let re = regex::Regex::new(RE).unwrap();
        let (l, _) = (LIVE.get(), PEAK.set(LIVE.get()));
        pass(&re, warm);
        let (peak, kept) = (PEAK.get() - l, LIVE.get() - l);
        let left = grew.iter().filter(|t| pass(&re, t) > 0).count();
        println!("warm text {warm:?}: peak {peak}, kept {kept}, then {left} of {} texts add", grew.len());
        left == 0
    };
    for warm in std::env::args().skip(2) {
        covers(&warm);
    }
    covers("zz");
    covers(&grew.join("+"));
}
