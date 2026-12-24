//! Engine A/B (bench/engine_ab/ab.sh): builds, merges and queries on synthetic text, no corpus needed.
//! usage: t9bench build <docs>                      a serial build
//!      | merge <docs> <segments> <threads>          W0's merge of appended segments, in memory
//!      | parts <docs> <scanners>                    a parallel build's merge of its scanners' files
//!      | flush <docs>                               16,384-row segments of a pending list
//!      | prepared <docs> <segments> <threads> <how> an inserter's merge (1 thread) and VACUUM's (more):
//!                                                   prepared, then assembled under a scratch directory
//!      | query <docs>                               ranked queries and counts over one serial build
//! <how> the rows were split: `appended` (each segment's ids after the last's), `dealt` (a run of 680
//! rows to each in turn, at random) or `row` (each row to any).
//! Each line printed: <phase>_seconds, the seconds, more fields, phase_instructions, the instructions.
use bitbm25::{AllVisible, BuildOptions, Builder, Merge, Part, Query, Search, Visibility};
use std::ops::RangeInclusive;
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

fn segment(docs: &[String], ids: impl Iterator<Item = u64>) -> bitbm25::Segment {
    let mut b = Builder::new(BuildOptions::default()).unwrap();
    for (d, id) in docs.iter().zip(ids) {
        b.add(id, d).unwrap();
    }
    b.finish().unwrap()
}

/// Row `i`'s heap address: 16 rows a page, as (page, offset) packed for a Postgres host.
fn tid(i: u64) -> u64 {
    (i / 16) << 16 | (i % 16 + 1)
}

/// `docs` in `k` segments, split as `how` says.
fn split(docs: &[String], k: usize, how: &str, r: &mut Rng) -> Vec<Part> {
    let mut to: Vec<Vec<usize>> = vec![Vec::new(); k];
    let run = match how {
        "appended" => docs.len().div_ceil(k),
        "dealt" => 680,
        "row" => 1,
        _ => panic!("usage"),
    };
    for (n, at) in (0..docs.len()).step_by(run).enumerate() {
        let k = if how == "appended" { n } else { (r.next() >> 32) as usize % k };
        to[k].extend(at..docs.len().min(at + run));
    }
    to.iter().map(|rows| Part::new(segment(&rows.iter().map(|&i| docs[i].clone()).collect::<Vec<_>>(), rows.iter().map(|&i| tid(i as u64))), None)).collect()
}

/// A heap's visibility map, as a Postgres host reads it: which pages aren't all-visible.
struct Heap {
    hidden: Vec<bool>,
    before: Vec<u32>, // pages hidden before each
    fetched: u64,
}

impl Heap {
    /// The pages `hidden` says aren't all-visible. (With none, the host still can't say so of all.)
    fn new(rows: usize, hidden: impl Fn(usize) -> bool) -> Heap {
        let hidden: Vec<bool> = (0..rows.div_ceil(16)).map(hidden).collect();
        let mut before = vec![0];
        hidden.iter().for_each(|&h| before.push(before.last().unwrap() + h as u32));
        Heap { hidden, before, fetched: 0 }
    }
}

impl Visibility for Heap {
    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool {
        ids.is_empty() || self.before[(ids.end() >> 16) as usize + 1] == self.before[(ids.start() >> 16) as usize]
    }
    fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
        self.fetched += ids.iter().filter(|&&id| self.hidden[(id >> 16) as usize]).count() as u64;
        Ok(ids.len() as u64)
    }
}

fn phase(name: &str, more: impl FnOnce() -> String) {
    let (i0, t) = (instructions(), Instant::now());
    let more = more();
    let (secs, ins) = (t.elapsed().as_secs_f64(), instructions() - i0);
    println!("{name}_seconds\t{secs:.4}\t{more}\tphase_instructions\t{ins}");
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let n: usize = a[2].parse().unwrap();
    let number = |i: usize| a[i].parse::<usize>().unwrap();
    let mut r = Rng(0x9e3779b97f4a7c15);
    let docs: Vec<String> = (0..n).map(|_| doc(&mut r)).collect();
    let scratch = std::env::temp_dir().join(format!("t9bench-{}", std::process::id()));
    match a[1].as_str() {
        "build" => phase("build", || format!("rows\t{}", segment(&docs, 0..).info().rows)),
        "merge" => {
            let per = n.div_ceil(number(3));
            let parts: Vec<Part> = docs.chunks(per).enumerate().map(|(i, c)| Part::new(segment(c, (i * per) as u64..), None)).collect();
            let mut out = Vec::new();
            phase("merge", || {
                let info = Merge::new(parts).unwrap().threads(number(4)).write_to(&mut out).unwrap();
                format!("rows\t{}\tbytes\t{}", info.rows, info.bytes)
            });
        }
        "parts" => {
            let parts = split(&docs, number(3), "dealt", &mut r);
            std::fs::create_dir_all(&scratch).unwrap();
            let mut out = Vec::new();
            phase("parts", || {
                let info = Merge::new(parts).unwrap().scratch(&scratch).write_to(&mut out).unwrap();
                format!("rows\t{}\tbytes\t{}", info.rows, info.bytes)
            });
        }
        "flush" => phase("flush", || {
            // a tenth of the rows took space that earlier rows had left
            let bytes: u64 = docs.chunks(16_384).map(|c| segment(c, (0..).map(|i| if i % 10 == 9 { tid(i * 7919 % 100_000) + 64 } else { tid(200_000 + i) })).info().bytes).sum();
            format!("bytes\t{bytes}")
        }),
        "prepared" => {
            let parts = split(&docs, number(3), &a[5], &mut r);
            std::fs::create_dir_all(&scratch).unwrap();
            phase("prepared", || {
                let done = Merge::new(parts).unwrap().threads(number(4)).scratch(&scratch).prepare().unwrap().assemble().unwrap();
                format!("bytes\t{}", done.len())
            });
        }
        "query" => {
            let mut o = BuildOptions::default();
            o.positions = true; // for the phrases
            let mut b = Builder::new(o).unwrap();
            docs.iter().zip((0..).map(tid)).for_each(|(d, id)| b.add(id, d).unwrap());
            let parts = vec![Part::new(b.finish().unwrap(), None)];
            let word = |r: &mut Rng, top: f64| Query::Term(format!("w{}", (top.powf((r.next() % 1_000_000) as f64 / 1_000_000.0)) as u64));
            let sets: Vec<Vec<Query>> = (0..100).map(|i| (0..2 + i % 3).map(|_| word(&mut r, 3000.0)).collect()).collect();
            let all = |q: &dyn Fn(&Vec<Query>) -> Query, f: &mut dyn FnMut(Search) -> u64| {
                let found: u64 = (0..5).flat_map(|_| &sets).map(|s| f(Search::new(parts.clone(), q(s)).unwrap())).sum();
                format!("found\t{found}")
            };
            let (or, and) = (|s: &Vec<Query>| Query::Or(s.clone()), |s: &Vec<Query>| Query::And(s.clone()));
            let phrase = |s: &Vec<Query>| Query::Phrase(s.iter().take(2).map(|q| if let Query::Term(t) = q { t.clone() } else { unreachable!() }).collect());
            let mut top = |s: Search| s.top_k(10).unwrap().len() as u64;
            phase("or_top10", || all(&or, &mut top));
            phase("and_top10", || all(&and, &mut top));
            phase("phrase_top10", || all(&phrase, &mut top));
            phase("or_count", || all(&or, &mut |s| s.count(&mut AllVisible).unwrap()));
            phase("and_count", || all(&and, &mut |s| s.count(&mut AllVisible).unwrap()));
            let newest = n / 16 * 9 / 10;
            let heaps: [(&str, &dyn Fn(usize) -> bool); 5] = [
                ("all_visible", &|_| false),
                ("page_in_500_hidden", &|p| p % 500 == 250),
                ("page_in_10_hidden", &|p| p % 10 == 5),
                ("newest_tenth_hidden", &|p| p >= newest),
                ("every_page_hidden", &|_| true),
            ];
            for (name, hidden) in heaps {
                let mut heap = Heap::new(n, hidden);
                phase(&format!("or_count_{name}"), || all(&or, &mut |s| s.count(&mut heap).unwrap()));
                phase(&format!("and_count_{name}"), || all(&and, &mut |s| s.count(&mut heap).unwrap()));
            }
        }
        _ => panic!("usage"),
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
