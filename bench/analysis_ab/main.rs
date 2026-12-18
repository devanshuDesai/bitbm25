//! Analysis A/B (bench/analysis_ab/ab.sh): the instructions of analyzing, or highlighting, every
//! line of a corpus, counted in process around the passes (the corpus read and one warm pass left
//! out). The result is a digest of the whole output, from one more pass after the counted ones:
//! every token with its byte range and position, or every highlight's marks (element, range,
//! parts, terms), parts, tokens, truncation and bytes read.
//! usage: abench analyze <analyzer> <corpus> | highlight <analyzer> <query> <corpus>
use bitbm25::{Analyzer, Highlighter, PositionGaps, TextValue};
use std::hash::{DefaultHasher, Hasher};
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

/// A 128-bit digest: two of std's SipHash streams, the second after a leading byte. Every item
/// opens with a tag and every string with its length, so one digest stands for one sequence of
/// items. std may change the hash between Rust releases: compare digests from one compiler (an
/// A/B builds both sides with one).
struct Digest(DefaultHasher, DefaultHasher);

impl Digest {
    fn new() -> Digest {
        let mut d = Digest(DefaultHasher::new(), DefaultHasher::new());
        d.1.write_u8(0xa5);
        d
    }
    fn tag(&mut self, t: u8) {
        self.0.write_u8(t);
        self.1.write_u8(t);
    }
    fn num(&mut self, n: usize) {
        self.0.write_u64(n as u64);
        self.1.write_u64(n as u64);
    }
    fn text(&mut self, s: &str) {
        self.num(s.len());
        self.0.write(s.as_bytes());
        self.1.write(s.as_bytes());
    }
    fn hex(&self) -> String {
        format!("{:016x}{:016x}", self.0.finish(), self.1.finish())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a: Analyzer = args[2].parse().expect("an analyzer");
    let corpus = std::fs::read_to_string(args.last().unwrap()).expect("the corpus");
    let lines: Vec<&str> = corpus.lines().collect();
    let hl = match args[1].as_str() {
        "analyze" => None,
        "highlight" => {
            let q = bitbm25::Query::parse_tin_leaf(&a, PositionGaps::default(), &args[3], &Default::default()).expect("a query").0;
            Some(Highlighter::new(&[q]).expect("a highlighter"))
        }
        m => panic!("unknown mode {m}"),
    };
    let pass = || {
        let mut n = 0u64;
        match &hl {
            None => {
                for l in &lines {
                    a.for_each_token(l, |t, _, _| n += t.len() as u64);
                }
            }
            Some(hl) => {
                for l in &lines {
                    n += hl.highlights(&a, PositionGaps::default(), TextValue::One(l)).expect("highlights").marks.len() as u64;
                }
            }
        }
        n
    };
    let warm = pass();
    let (i0, t) = (instructions(), Instant::now());
    let mut out = 0;
    for _ in 0..3 {
        out = std::hint::black_box(pass());
    }
    let (secs, ins) = (t.elapsed().as_secs_f64(), instructions() - i0);
    assert_eq!(out, warm);
    let mut d = Digest::new();
    for l in &lines {
        match &hl {
            None => a.for_each_token(l, |t, span, position| {
                d.tag(1);
                d.text(t);
                d.num(span.start);
                d.num(span.end);
                d.num(position as usize);
            }),
            Some(hl) => {
                let h = hl.highlights(&a, PositionGaps::default(), TextValue::One(l)).expect("highlights");
                for m in &h.marks {
                    d.tag(2);
                    d.num(m.element as usize);
                    d.num(m.range.start);
                    d.num(m.range.end);
                    d.num(m.parts.len());
                    m.parts.iter().for_each(|&p| d.num(p as usize));
                    d.num(m.terms.len());
                    m.terms.iter().for_each(|t| d.text(t));
                }
                for p in &h.parts {
                    d.tag(3);
                    d.text(p);
                }
                for (element, range) in &h.tokens {
                    d.tag(4);
                    d.num(*element as usize);
                    d.num(range.start);
                    d.num(range.end);
                }
                d.tag(5);
                d.num(h.truncated as usize);
                d.num(h.read_bytes);
            }
        }
        d.tag(0);
    }
    println!("{}_seconds\t{secs:.4}\tresult\t{}\tphase_instructions\t{ins}", args[1], d.hex());
}
