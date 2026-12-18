//! Analysis A/B (bench/analysis_ab/ab.sh): the instructions of analyzing, or highlighting, every
//! line of a corpus, counted in process around the passes (the corpus read and one warm pass left
//! out).
//! usage: abench analyze <analyzer> <corpus> | highlight <analyzer> <query> <corpus>
use bitbm25::{Analyzer, Highlighter, PositionGaps, TextValue};
use std::time::Instant;

extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}

/// This process's retired instructions (rusage_info_v4's ri_instructions, as bench/engine_ab's).
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    // SAFETY: a buffer larger than rusage_info_v4; flavor 4 is RUSAGE_INFO_V4
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0, "proc_pid_rusage");
    b[2 + 29]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a: Analyzer = args[2].parse().expect("an analyzer");
    let corpus = std::fs::read_to_string(args.last().unwrap()).expect("the corpus");
    let lines: Vec<&str> = corpus.lines().collect();
    let pass: Box<dyn Fn() -> u64> = match args[1].as_str() {
        "analyze" => Box::new(|| {
            let mut n = 0u64;
            for l in &lines {
                a.for_each_token(l, |t, _, _| n += t.len() as u64);
            }
            n
        }),
        "highlight" => {
            let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), &args[3], &Default::default()).expect("a query").0;
            let hl = Highlighter::new(&[q]).expect("a highlighter");
            Box::new(move || {
                let mut n = 0u64;
                for l in &lines {
                    n += hl.highlights(&a, PositionGaps::default(), TextValue::One(l)).expect("highlights").marks.len() as u64;
                }
                n
            })
        }
        m => panic!("unknown mode {m}"),
    };
    let warm = pass();
    let (i0, t) = (instructions(), Instant::now());
    let mut out = 0;
    for _ in 0..3 {
        out = std::hint::black_box(pass());
    }
    let (secs, ins) = (t.elapsed().as_secs_f64(), instructions() - i0);
    assert_eq!(out, warm);
    println!("{}_seconds\t{secs:.4}\tresult\t{out}\tphase_instructions\t{ins}", args[1]);
}
