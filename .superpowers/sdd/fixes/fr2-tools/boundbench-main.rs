//! The instructions of one highlight bound (`Highlighter::bound`), per call, for a short value.
use bitbm25::{Analyzer, Downstream, Highlighter, PositionGaps, TextValue};
extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0);
    b[2 + 29]
}
fn main() {
    let line = "decorum counterpoise intimidated poured aug infantine chintz wielded crops georges crawl housed folks peace subordinate drama";
    for (an, q) in [("standard", "house"), ("standard stem=english", "tion OR \"the house\""), ("standard", "a OR b OR c"), ("standard", "w5 NEAR/3 w9")] {
        let a: Analyzer = an.parse().unwrap();
        let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), q, &Default::default()).expect("a query").0;
        let hl = Highlighter::new(&[q]).unwrap();
        let then = Downstream { fixed: 100, per_mark: 64, ..Downstream::default() };
        let n = 1_000_000u64;
        let mut acc = 0u64;
        let i0 = instructions();
        for k in 0..n {
            let l = &line[..line.len() - (k as usize & 7)];
            acc = acc.wrapping_add(std::hint::black_box(&hl).bound(&a, &TextValue::One(std::hint::black_box(l)), false, std::hint::black_box(&then)));
        }
        let ins = instructions() - i0;
        println!("{an}: {} instructions a bound ({acc})", ins / n);
        let i0 = instructions();
        for k in 0..n {
            acc = acc.wrapping_add(bitbm25::__bench_most(std::hint::black_box(&a), std::hint::black_box(100 + (k & 7))) as u64);
        }
        println!("  most: {}", (instructions() - i0) / n);
        let i0 = instructions();
        for k in 0..n {
            let l = &line[..line.len() - (k as usize & 7)];
            acc = acc.wrapping_add(bitbm25::__bench_read_size(std::hint::black_box(&a), &TextValue::One(std::hint::black_box(l))));
        }
        println!("  read_size: {} ({acc})", (instructions() - i0) / n);
        let fh = bitbm25::FieldHighlighter::new(hl.clone(), a.clone(), PositionGaps::default());
        let i0 = instructions();
        for k in 0..n {
            let l = &line[..line.len() - (k as usize & 7)];
            acc = acc.wrapping_add(std::hint::black_box(&fh).bound(&TextValue::One(std::hint::black_box(l)), false, std::hint::black_box(&then)));
        }
        println!("  remembered: {} ({acc})", (instructions() - i0) / n);
    }
}
