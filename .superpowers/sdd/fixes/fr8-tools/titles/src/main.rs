//! fixes-fr8 item 2: what a field highlighter's short slots save, in instructions a call
//! (fixes-fr3's titles-main.rs, with the calls a highlight makes too): 1,600 titles of varied
//! lengths (2 to 41 words, 178 byte lengths) and the 8-word titles, through a bound snippet's
//! engine part, a highlight's (its marks merged and rendered), and a highlight whose query marks
//! nothing; 20 passes after a warm-up; instructions retired by the process (proc_pid_rusage). On
//! Linux, given a case's number (0 to 5), it runs that case alone with its passes in `ab_phase`,
//! for callgrind to count (fr8-titles-linux.sh).
use bitbm25::{Analyzer, Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, TextValue};
#[cfg(target_os = "macos")]
fn instructions() -> u64 {
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        fn getpid() -> i32;
    }
    let mut b = [0u64; 64];
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0);
    b[2 + 29]
}
#[cfg(not(target_os = "macos"))]
fn instructions() -> u64 {
    0 // callgrind's to count
}
/// The counted passes, a function of their own for `--toggle-collect=ab_phase`.
#[no_mangle]
#[inline(never)]
fn ab_phase(run: &mut dyn FnMut()) {
    run()
}
fn main() {
    let word = |g: u64, i: u64| format!("w{}", (g * 7 + i * 13) % 997);
    let varied: Vec<String> = (1..=1600u64).map(|g| (1..=2 + (g * 37) % 40).map(|i| if i == 1 { "apple".to_string() } else { word(g, i) }).collect::<Vec<_>>().join(" ")).collect();
    let eight: Vec<String> = (1..=2000u64).map(|g| (1..=8u64).map(|i| if (g + i) % 10 == 0 { "apple".to_string() } else { word(g, i) }).collect::<Vec<_>>().join(" ")).filter(|t| t.contains("apple")).collect();
    let a: Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
    let only: Option<usize> = std::env::args().nth(1).map(|a| a.parse().expect("a case's number"));
    let mut case = 0;
    for (set, ts) in [("varied", &varied), ("8-word", &eight)] {
        for (what, query, snippet) in [("snippet", "apple", true), ("highlight", "apple", false), ("highlight, no match", "zebra", false)] {
            case += 1;
            if only.is_some_and(|n| n != case - 1) {
                continue;
            }
            let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), query, &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let fh = FieldHighlighter::new(hl, a.clone(), PositionGaps::default());
            let mut n = 0usize;
            let mut run = || {
                for t in ts.iter() {
                    if snippet {
                        let then = Downstream { fixed: 1024, per_token: 48, per_mark: 300, per_term: 900, per_term_byte: 8 };
                        let h = fh.highlights_within(TextValue::One(t), true, &Budget { bytes: 1 << 30, then }).unwrap();
                        let marks = bitbm25::mark_scores(&h, Some(&|_t: &str| 1600)).unwrap();
                        let f = bitbm25::fragments(h.tokens.iter().map(|(_, r)| r.clone()), &marks, 30).unwrap();
                        let best = bitbm25::best_fragment(&f).unwrap();
                        n += bitbm25::fragment_html(&t[..h.read_bytes], best, "<b>", "</b>").unwrap().len();
                    } else {
                        let then = Downstream { fixed: 3 * t.len() as u64 + 100, per_mark: 231, ..Downstream::default() };
                        let h = fh.highlights_within(TextValue::One(t), false, &Budget { bytes: 1 << 30, then }).unwrap();
                        let merged = bitbm25::merge_touching(&h.marks, &|| false).unwrap();
                        n += bitbm25::render_tags(t, &merged, &h.parts, "<b>", "</b>").unwrap().len();
                    }
                }
            };
            run();
            let i0 = instructions();
            ab_phase(&mut || (0..20).for_each(|_| run()));
            println!("{set}, {what}: {} instructions a call ({} calls, output {n})", (instructions() - i0) / (20 * ts.len() as u64), ts.len());
        }
    }
}
