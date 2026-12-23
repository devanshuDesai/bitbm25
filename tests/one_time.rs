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
/// it reports: `zz`, and each text that takes the regular expression to a state of its own
/// (`fr8-tools/reskip`). On a second thread too, as a library's caller may have.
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
            let states = ["a.", "a%", "a\u{3400}", "a\u{20000}", "a.0", "a.\u{F900}", "a.\u{20000}", "a%0", "a%\u{F900}", "a%\u{20000}", "a.0%"];
            for text in ["zz", "z9.5%", "\u{3400}a5\u{20000}7%", "x+y#z&1_2-3"].into_iter().chain(states) {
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

/// fixes-fr8 item 8: what each dictionary tokenizer builds in a backend, once, is what the error
/// page says: from naming the analyzer to its first text, by a process that has built nothing, the
/// heap kept and the most held at once are within the page's two figures (MB, one decimal), and no
/// more than a twentieth below them.
#[cfg(any(feature = "jieba", feature = "chinese-convert", feature = "lindera-ja", feature = "lindera-ko", feature = "lindera-zh"))]
#[test]
fn first_uses_are_what_the_page_says() {
    const FORM: &str = "BITBM25_ONE_TIME_FORM";
    let used = |form: &str| {
        let before = LIVE.get();
        PEAK.set(before);
        let a: bitbm25::Analyzer = form.parse().unwrap();
        a.for_each_token("漢字", |_, _, _| {});
        println!("first use: {} {}", LIVE.get() - before, PEAK.get() - before);
    };
    if let Ok(form) = std::env::var(FORM) {
        return used(&form);
    }
    let page = include_str!("../pg/docs/errors/highlight-memory-limit.md");
    // the page's line, and a form whose first use is all of it
    #[allow(unused_mut)]
    let mut lines: Vec<(&str, &str)> = Vec::new();
    #[cfg(feature = "jieba")]
    lines.push(("- `jieba`:", "jieba"));
    #[cfg(feature = "chinese-convert")]
    lines.push(("- `chinese_convert`:", "chinese_compatible convert=t2s"));
    #[cfg(feature = "lindera-ja")]
    lines.push(("- `lindera_ja`:", "lindera_ja"));
    #[cfg(feature = "lindera-ko")]
    lines.push(("- `lindera_ko`:", "lindera_ko"));
    #[cfg(feature = "lindera-zh")]
    lines.push(("- `lindera_zh`:", "lindera_zh"));
    let mut wrong = Vec::new();
    for (start, form) in lines {
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "first_uses_are_what_the_page_says", "--nocapture", "--test-threads=1"]).env(FORM, form).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let measured: Vec<f64> = said.lines().find_map(|l| l.split_once("first use: ")).unwrap_or_else(|| panic!("{form}: {said}")).1.split(' ').map(|n| n.parse::<f64>().unwrap() / f64::from(1 << 20)).collect();
        let line = page.lines().map(str::trim_start).find(|l| l.starts_with(start)).unwrap_or_else(|| panic!("the page has no line {start:?}"));
        let given: Vec<f64> = line.split(" MB").filter_map(|w| w.rsplit(' ').next()?.parse().ok()).collect();
        eprintln!("{form}: kept {:.2} MB, at most {:.2} MB; the page gives {given:?}", measured[0], measured[1]);
        if given.len() != 2 || given.iter().zip(&measured).any(|(g, m)| m > g || *g > m * 1.05 + 0.1) {
            wrong.push(format!("{form}: kept {:.2} MB, at most {:.2} MB, where the page gives {given:?}", measured[0], measured[1]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr8 item 8: what a call site prepares for a query is sized by the query, as the error page
/// gives it: at most 8 kB for the highlighter itself with its first table, and at most 140 bytes a
/// word for a query of 1,000 words.
#[test]
fn a_prepared_query_is_what_the_page_says() {
    use bitbm25::{Analyzer, FieldHighlighter, Highlighter, PositionGaps, Query};
    let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
    let words: Vec<String> = (0..1000).map(|i| format!("w{i}")).collect();
    let own = std::mem::size_of::<FieldHighlighter>();
    for text in [words.join(" OR "), format!("\"{}\"", words.join(" "))] {
        let before = LIVE.get();
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, &text, &Default::default()).unwrap().0;
        let site = FieldHighlighter::new(Highlighter::new(std::slice::from_ref(&q)).unwrap(), a.clone(), PositionGaps::Collapse);
        drop(q);
        let kept = LIVE.get() - before;
        eprintln!("{:.12}...: {own} bytes itself, {kept} for 1,000 words", text);
        assert!(own <= 8 << 10 && kept <= 140 * words.len(), "{:.12}...: {own} bytes itself, {kept} for 1,000 words", text);
        drop(site);
    }
}

/// fixes-fr10: what a regular expression's compiled form takes at a call site is what the error page
/// says, in a query and in a `regex` tokenizer: what it keeps for `\b\w{50}\b`, the most it holds
/// while that is made, and the most a query's keeps whatever the expression, tried with the longest
/// `\w{n}` of a few that isn't refused, whose most held while it is made the page gives too.
#[test]
fn a_compiled_expression_is_what_the_page_says() {
    use bitbm25::{Analyzer, FieldHighlighter, Highlighter, PositionGaps, Query};
    alone("a_compiled_expression_is_what_the_page_says", || {
        // the figure between two texts of the page, its lines joined
        let page = include_str!("../pg/docs/errors/highlight-memory-limit.md").split_whitespace().collect::<Vec<_>>().join(" ");
        let given = |start: &str, end: &str| -> f64 {
            let rest = page.split_once(start).unwrap_or_else(|| panic!("the page has no {start:?}")).1;
            let figure = rest.split_once(end).unwrap_or_else(|| panic!("the page has no {end:?} after {start:?}")).0;
            figure.trim().parse().unwrap_or_else(|e| panic!("{start:?} {figure:?}: {e}"))
        };
        let (query, any) = (given("70 kB for `\\w+`,", "MB for `\\b\\w{50}\\b`"), given("and at most", "MB for any expression in a query"));
        let (making, tokenizer) = (given("holds more than it keeps: up to", "MB for `\\b\\w{50}\\b`, in a query or a tokenizer"), given("`regex` tokenizer adds its compiled form,", "MB for `\\b\\w{50}\\b`"));
        let making_largest = given("in a query or a tokenizer, and", "MB for `\\w{200}`");
        // (kept, most held) in MB, as the page counts them
        let mb = |n: usize| n as f64 / f64::from(1 << 20);
        let site = |pattern: String| {
            let before = LIVE.get();
            PEAK.set(before);
            let hl = Highlighter::new(&[Query::Regex(pattern)]).ok()?;
            let site = FieldHighlighter::new(hl, Analyzer::whitespace(), PositionGaps::Collapse);
            let sizes = (mb(LIVE.get() - before), mb(PEAK.get() - before));
            drop(site);
            Some(sizes)
        };
        let q = site(r"\b\w{50}\b".into()).unwrap();
        let before = LIVE.get();
        PEAK.set(before);
        let a: Analyzer = format!("regex regex={}", bitbm25::encode_analyzer_value(r"\b\w{50}\b")).parse().unwrap();
        let t = (mb(LIVE.get() - before), mb(PEAK.get() - before));
        drop(a);
        let (n, largest) = [500, 400, 300, 200, 100].iter().find_map(|n| Some((n, site(format!(r"\w{{{n}}}"))?))).expect("one that isn't refused");
        eprintln!("MB kept and held at most: a query's {q:?}, a tokenizer's {t:?}, a query's \\w{{{n}}} {largest:?}; the page gives {query}, {tokenizer}, {making} and {any}");
        let near = |measured: f64, given: f64| measured <= given && given <= measured * 1.05 + 0.1;
        assert!(near(q.0, query) && near(t.0, tokenizer), "kept: {q:?}, {t:?}");
        assert!(q.1.max(t.1) <= making && making <= q.1.max(t.1) * 1.4, "at most: {q:?}, {t:?}");
        assert!(largest.0 > 2.0 * q.0 && largest.0 <= any, "\\w{{{n}}}: {largest:?}");
        assert!(*n == 200 && near(largest.1, making_largest), "\\w{{{n}}} while it is made: {largest:?}");
    });
}

/// fixes-fr9: a `regex` tokenizer's search state is built at its call site's first document, outside
/// every call's limit, so it has a bound of its own whatever the expression, which the error page
/// gives. 500 capture groups or 50 letters between word boundaries, over Thai letters (the lazy DFA
/// stops at a byte past ASCII beside a Unicode word boundary) kept a slot of every group for every
/// state: 280 MB, though a tokenizer takes whole matches only. With it, expressions built to grow
/// each other part: empty alternatives in a loop, a DFA of exponentially many states, a Unicode
/// class, a long alternation between word boundaries; and 200 words in any case, which run on the
/// backtracker, and words of letters with some of two, which would pass the figure on it and run
/// without (fixes-fr10).
#[test]
fn a_regex_tokenizers_search_state_within_its_bound() {
    alone("a_regex_tokenizers_search_state_within_its_bound", || {
        // the page's figure: what an expression is held to with the backtracker, and what the proof
        // gives for any without it is within that (`heap_bound::tokenizer_state`)
        const MOST: usize = 100 << 20;
        let (without, with) = bitbm25::oracle::regex_tokenizer_state();
        assert!(include_str!("../pg/docs/errors/highlight-memory-limit.md").contains("at most 100 MB for any expression") && with as usize == MOST && without <= with, "proved {without} and {with}, on the page {MOST}");
        let ab: String = (0..1usize << 15).map(|i| if i.wrapping_mul(2_654_435_761) >> 13 & 1 == 1 { 'a' } else { 'b' }).collect();
        let thai = "ก".repeat(50) + " " + &"ก é b ".repeat(400);
        let long = (0..500).map(|i| format!("w{i}")).collect::<Vec<_>>().join("|");
        let words = (0..200).map(|i| format!("{}{i}", ["able", "bore", "cold", "dune"][i % 4])).collect::<Vec<_>>().join("|");
        let letters = ('a'..='z').map(String::from).collect::<Vec<_>>().join("|");
        let mixed: String = (0..400).map(|i| format!("{}{} é ก churché ", ["ABLE", "Bore", "cold", "dune"][i % 4], i % 200)).collect();
        let cases = [
            ("a list of words", format!(r"(?i)\b(?:{words})\b"), &mixed),
            ("letters, some of two", format!(r"(?i)\b(?:{letters}|é|ü|ñ|ø|ch|th){{1,64}}\b"), &mixed),
            ("500 groups", format!(r"{}|\b\w{{50}}\b", "(a)".repeat(500)), &thai),
            ("empty alternatives", format!(r"\b(?:(?:{}é){{8}})*b\b", "|".repeat(1200)), &thai),
            ("many states", "[ab]*a[ab]{14}".to_string(), &ab),
            ("a Unicode class", r"\w+".to_string(), &thai),
            ("a long alternation", format!(r"\b(?:{long}|ก|é)\b"), &thai),
        ];
        let mut wrong = Vec::new();
        for (what, pattern, text) in cases {
            let a: bitbm25::Analyzer = format!("regex regex={}", bitbm25::encode_analyzer_value(&pattern)).parse().unwrap();
            let before = LIVE.get();
            PEAK.set(before);
            let mut tokens = 0;
            a.for_each_token(text, |_, _, _| tokens += 1);
            let (peak, kept) = (PEAK.get() - before, LIVE.get() - before);
            eprintln!("{what}: the first text peaks at {peak} bytes and keeps {kept}, {tokens} tokens");
            if peak > MOST || tokens == 0 {
                wrong.push(format!("{what}: a peak of {peak} bytes, {tokens} tokens"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}
