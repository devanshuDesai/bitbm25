//! Engine A/B (bench/engine_ab/ab.sh): W0's build and merge on synthetic text, no corpus needed.
//! usage: t9bench build <docs> | merge <docs> <segments> <threads>
use bitbm25::{BuildOptions, Builder, Merge, Part};
use std::time::Instant;

extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}

/// This process's retired instructions, all threads (rusage_info_v4's ri_instructions: the 16-byte
/// uuid, then u64 fields, ri_instructions the 30th).
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    // SAFETY: a buffer larger than rusage_info_v4; flavor 4 is RUSAGE_INFO_V4
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0, "proc_pid_rusage");
    b[2 + 29]
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// A document of 30-120 words, Zipf-like over a 60,000-word vocabulary.
fn doc(r: &mut Rng) -> String {
    let n = 30 + (r.next() % 90) as usize;
    let mut s = String::with_capacity(n * 8);
    for i in 0..n {
        if i > 0 {
            s.push(' ');
        }
        let u = (r.next() % 1_000_000) as f64 / 1_000_000.0;
        let w = (60_000f64.powf(u)) as u64;
        s.push_str(&format!("w{w}"));
    }
    s
}

fn segment(docs: &[String], first: u64) -> bitbm25::Segment {
    let mut b = Builder::new(BuildOptions::default()).unwrap();
    for (i, d) in docs.iter().enumerate() {
        b.add(first + i as u64, d).unwrap();
    }
    b.finish().unwrap()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let n: usize = a[2].parse().unwrap();
    let mut r = Rng(0x9e3779b97f4a7c15);
    let docs: Vec<String> = (0..n).map(|_| doc(&mut r)).collect();
    match a[1].as_str() {
        "build" => {
            let (i0, t) = (instructions(), Instant::now());
            let s = segment(&docs, 0);
            let (secs, ins) = (t.elapsed().as_secs_f64(), instructions() - i0);
            println!("build_seconds\t{secs:.4}\trows\t{}\tphase_instructions\t{ins}", s.info().rows);
        }
        "merge" => {
            let (k, threads): (usize, usize) = (a[3].parse().unwrap(), a[4].parse().unwrap());
            let per = n.div_ceil(k);
            let parts: Vec<Part> = docs.chunks(per).enumerate().map(|(i, c)| Part::new(segment(c, (i * per) as u64), None)).collect();
            let mut out = Vec::new();
            let (i0, t) = (instructions(), Instant::now());
            let info = Merge::new(parts).unwrap().threads(threads).write_to(&mut out).unwrap();
            let (secs, ins) = (t.elapsed().as_secs_f64(), instructions() - i0);
            println!("merge_seconds\t{secs:.4}\trows\t{}\tbytes\t{}\tphase_instructions\t{ins}", info.rows, out.len());
        }
        _ => panic!("usage"),
    }
}
