//! Engine A/B (bench/engine_ab/ab.sh): builds, merges and queries on synthetic text, no corpus needed.
//! usage: t9bench build <docs>                      a serial build
//!      | merge <docs> <segments> <threads>          W0's merge of appended segments, in memory
//!      | parts <docs> <scanners>                    a parallel build's merge of its scanners' files
//!      | flush <docs>                               16,384-row segments of a pending list
//!      | prepared <docs> <segments> <threads> <how> an inserter's merge (1 thread) and VACUUM's (more):
//!                                                   prepared, then assembled under a scratch directory
//!      | runs <docs> <runs> <how> <MiB> [<rows>]    the merge that ends a build, from its runs' files into
//!                                                   a file, in that much memory (0: no limit); on a
//!                                                   version without `BuildMerge`, `Merge::as_one_build`
//!                                                   under a scratch directory, which takes what it needs
//!      | query <docs>                               ranked queries and counts over one serial build
//! <how> the rows were split: `appended` (each segment's ids after the last's), `dealt` (a run of 680
//! rows to each in turn, at random), `row` (each row to any) or, for `runs`, `small` (appended, the
//! last run a tenth of the others).
//! build, parts, flush and prepared take one argument more, what the rows hold: `text`, one text
//! field (the default); `paths`, an index of only jsonb columns: two text fields, about as long, and
//! no order field in the schema; `columns`, no text: one integer column. Merges of `columns` are little
//! work, and the allocator's state moves them by 5% from run to run of one binary: compare a version
//! with itself before trusting less than that. `runs` also takes `positions` (four text fields with
//! positions), `keywords` (a text field and keyword columns of 8, 20,000 and all but unique values,
//! and an array of tags) and `one` (a text field, as a schema's).
//! Each line printed: <phase>_seconds, the seconds, more fields, phase_instructions, the instructions.
use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Merge, Part, Query, Schema, SchemaId, Search, TextValue, Value, Visibility};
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

/// A checksum to compare two versions' outputs by.
fn crc(b: &[u8]) -> u64 {
    b.chunks(8).fold(0xcbf2_9ce4_8422_2325, |h: u64, w| (h ^ w.iter().fold(0, |x, &b| x << 8 | b as u64)).wrapping_mul(0x100_0000_01b3).rotate_left(23))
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

/// The schema of rows that hold `what`; None for `text`.
fn schema(what: &str) -> Option<Schema> {
    let (fields, columns) = match what {
        "text" => return None,
        "paths" => (vec![FieldSpec::new(Analyzer::whitespace()); 2], vec![]),
        "columns" => (vec![], vec![ColumnSpec::new(ColumnKind::Int, false)]),
        "one" => (vec![FieldSpec::new(Analyzer::whitespace())], vec![]),
        "positions" => (vec![positions(); 4], vec![]),
        "keywords" => (vec![FieldSpec::new(Analyzer::whitespace())], [false, false, false, true].map(|multi| ColumnSpec::new(ColumnKind::Keyword, multi)).to_vec()),
        _ => panic!("usage"),
    };
    let mut s = Schema::new(SchemaId { base: 1, paths: 0 }, fields, columns);
    s.order_field = matches!(what, "one" | "positions" | "keywords").then_some(0);
    Some(s)
}

fn positions() -> FieldSpec {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    f
}

/// The merge that ends a build: `runs`' files into one at `to`, its working files under `dir`.
/// Returns its length, the bytes written to working files, and the most they held at once.
#[cfg(feature = "build_merge")]
fn end_build(runs: &[std::path::PathBuf], what: &str, memory: usize, dir: &std::path::Path, to: &std::path::Path) -> (u64, u64, u64) {
    use bitbm25::{Scratch, ScratchFile, Segment};
    use std::io::{self, Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::Arc;

    #[derive(Default)]
    struct Bytes {
        written: AtomicU64,
        held: AtomicU64,
        most: AtomicU64,
    }
    struct Files<'d>(&'d std::path::Path, Arc<Bytes>);
    struct Temp {
        f: std::fs::File,
        n: u64,
        bytes: Arc<Bytes>,
    }
    struct Mapped(Arc<dyn AsRef<[u8]> + Send + Sync>, #[allow(dead_code)] Temp);
    impl Drop for Temp {
        fn drop(&mut self) {
            self.bytes.held.fetch_sub(self.n, Relaxed);
        }
    }
    impl AsRef<[u8]> for Mapped {
        fn as_ref(&self) -> &[u8] {
            (*self.0).as_ref()
        }
    }
    impl Scratch for Files<'_> {
        fn create(&self) -> io::Result<Box<dyn ScratchFile>> {
            let path = self.0.join("working");
            let f = std::fs::File::options().read(true).write(true).create_new(true).open(&path)?;
            std::fs::remove_file(path)?; // gone once it is closed
            Ok(Box::new(Temp { f, n: 0, bytes: self.1.clone() }))
        }
    }
    impl Write for Temp {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let n = self.f.write(b)? as u64;
            self.n += n;
            self.bytes.written.fetch_add(n, Relaxed);
            let held = self.bytes.held.fetch_add(n, Relaxed) + n;
            self.bytes.most.fetch_max(held, Relaxed);
            Ok(n as usize)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for Temp {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.f.seek(to)
        }
    }
    impl ScratchFile for Temp {
        fn map(self: Box<Self>) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>> {
            Ok(Arc::new(Mapped(Segment::map_file(&self.f)?, *self)))
        }
    }
    let bytes = Arc::new(Bytes::default());
    let runs = runs.iter().map(|p| Segment::map_file(&std::fs::File::open(p).unwrap()).unwrap()).collect();
    let mut out = std::fs::File::create(to).unwrap();
    let merge = bitbm25::BuildMerge::new(schema(what).map(Arc::new), runs);
    let merge = if memory > 0 { merge.memory(memory) } else { merge };
    let info = merge.write_to(&Files(dir, bytes.clone()), &mut out).unwrap();
    (info.bytes, bytes.written.load(Relaxed), bytes.most.load(Relaxed))
}

#[cfg(not(feature = "build_merge"))]
fn end_build(runs: &[std::path::PathBuf], what: &str, _: usize, dir: &std::path::Path, to: &std::path::Path) -> (u64, u64, u64) {
    let parts = runs.iter().map(|p| Part::new(bitbm25::Segment::open(p).unwrap(), None)).collect();
    let mut out = std::io::BufWriter::new(std::fs::File::create(to).unwrap());
    let bytes = merge(parts, what).as_one_build().scratch(dir).write_to(&mut out).unwrap().bytes;
    std::io::Write::flush(&mut out).unwrap();
    (bytes, bytes, bytes) // at least: it assembles the segment in a working file
}

fn segment(docs: &[String], ids: impl Iterator<Item = u64>, what: &str, flush: bool) -> bitbm25::Segment {
    let mut o = BuildOptions::default();
    o.schema = schema(what);
    if flush && what == "columns" {
        o.tuning = "order=added".into(); // as pg_bitbm25 flushes rows without text
    }
    let mut b = Builder::new(o).unwrap();
    if !flush {
        b = b.as_one_build();
    }
    let mut r = Rng(0x2545f4914f6cdd1d ^ docs.len() as u64);
    for (d, id) in docs.iter().zip(ids) {
        match what {
            "paths" => {
                // cut at any space, or at either end
                let at = (r.next() >> 32) as usize % (d.split(' ').count() + 1);
                let at = d.match_indices(' ').map(|m| m.0).nth(at.wrapping_sub(1)).unwrap_or(if at == 0 { 0 } else { d.len() });
                b.add_row(id, &[Some(TextValue::One(&d[..at])), Some(TextValue::One(&d[at..]))], &[])
            }
            "columns" => b.add_row(id, &[], &[Value::Int(d.len() as i64)]),
            "one" => b.add_row(id, &[Some(TextValue::One(d))], &[]),
            "positions" => {
                // a title, a body, and two between them
                let mut cuts = d.match_indices(' ').map(|m| m.0);
                let (a, b1) = (cuts.next().unwrap_or(0), cuts.nth(4).unwrap_or(0));
                let c = cuts.nth(9).unwrap_or(b1);
                b.add_row(id, &[Some(TextValue::One(&d[c..])), Some(TextValue::One(&d[..a])), Some(TextValue::One(&d[a..b1.max(a)])), Some(TextValue::One(&d[b1.max(a)..c.max(b1.max(a))]))], &[])
            }
            "keywords" => {
                let x = r.next() >> 20;
                let word = |s: String| Value::Keyword(s.into_bytes().into());
                let tags = (0..x % 4).map(|i| word(format!("tag-{}", (x >> (8 * i)) % 200))).collect::<Vec<_>>();
                b.add_row(id, &[Some(TextValue::One(d))], &[word(format!("status-{}", x % 8)), word(format!("customer/{:05}", x % 20_000)), word(format!("https://example.com/{x:x}/{id}")), Value::Multi(tags.into())])
            }
            _ => b.add(id, d),
        }
        .unwrap();
    }
    b.finish().unwrap()
}

fn merge(parts: Vec<Part>, what: &str) -> Merge {
    match schema(what) {
        Some(s) => Merge::in_schema(s.into(), parts),
        None => Merge::new(parts),
    }
    .unwrap()
}

/// `as_one_build` for commits before it, whose builders and merges all kept one order. (Where the type
/// has the method, that is the one called.)
#[allow(dead_code)]
trait Before: Sized {
    fn as_one_build(self) -> Self {
        self
    }
}
impl Before for Merge {}
impl Before for Builder {}

/// Row `i`'s heap address: 16 rows a page, as (page, offset) packed for a Postgres host.
fn tid(i: u64) -> u64 {
    (i / 16) << 16 | (i % 16 + 1)
}

/// `docs` in `k` segments, split as `how` says.
fn split(docs: &[String], k: usize, how: &str, what: &str, r: &mut Rng) -> Vec<Part> {
    let mut to: Vec<Vec<usize>> = vec![Vec::new(); k];
    let run = match how {
        "appended" => docs.len().div_ceil(k),
        "small" => (docs.len() * 10).div_ceil(10 * k - 9),
        "dealt" => 680,
        "row" => 1,
        _ => panic!("usage"),
    };
    for (n, at) in (0..docs.len()).step_by(run).enumerate() {
        let k = if matches!(how, "appended" | "small") { n } else { (r.next() >> 32) as usize % k };
        to[k].extend(at..docs.len().min(at + run));
    }
    to.iter().map(|rows| Part::new(segment(&rows.iter().map(|&i| docs[i].clone()).collect::<Vec<_>>(), rows.iter().map(|&i| tid(i as u64)), what, false), None)).collect()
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
    let what = |i: usize| a.get(i).map_or("text", |w| w);
    let scratch = std::env::temp_dir().join(format!("t9bench-{}", std::process::id()));
    match a[1].as_str() {
        "build" => phase("build", || format!("rows\t{}", segment(&docs, 0.., what(3), false).info().rows)),
        "merge" => {
            let per = n.div_ceil(number(3));
            let parts: Vec<Part> = docs.chunks(per).enumerate().map(|(i, c)| Part::new(segment(c, (i * per) as u64.., "text", false), None)).collect();
            let mut out = Vec::new();
            phase("merge", || {
                let info = Merge::new(parts).unwrap().threads(number(4)).write_to(&mut out).unwrap();
                format!("rows\t{}\tbytes\t{}", info.rows, info.bytes)
            });
        }
        "parts" => {
            // (which of two equally long fields a file's rows pick is luck: ten tables average it)
            let tables = if what(4) == "paths" { 10 } else { 1 };
            let tables: Vec<Vec<Part>> = docs.chunks(n.div_ceil(tables)).map(|d| split(d, number(3), "dealt", what(4), &mut r)).collect();
            std::fs::create_dir_all(&scratch).unwrap();
            let mut out = Vec::new();
            phase("parts", || {
                tables.into_iter().for_each(|parts| drop(merge(parts, what(4)).as_one_build().scratch(&scratch).write_to(&mut out).unwrap()));
                format!("bytes\t{}", out.len())
            });
        }
        "flush" => phase("flush", || {
            // a tenth of the rows took space that earlier rows had left
            let bytes: u64 = docs.chunks(16_384).map(|c| segment(c, (0..).map(|i| if i % 10 == 9 { tid(i * 7919 % 100_000) + 64 } else { tid(200_000 + i) }), what(3), true).info().bytes).sum();
            format!("bytes\t{bytes}")
        }),
        "prepared" => {
            let parts = split(&docs, number(3), &a[5], what(6), &mut r);
            std::fs::create_dir_all(&scratch).unwrap();
            phase("prepared", || {
                let done = merge(parts, what(6)).threads(number(4)).scratch(&scratch).prepare().unwrap().assemble().unwrap();
                format!("bytes\t{}", done.len())
            });
        }
        "runs" => {
            let what = a.get(6).map_or("one", |w| w);
            std::fs::create_dir_all(&scratch).unwrap();
            let runs: Vec<std::path::PathBuf> = split(&docs, number(3), &a[4], what, &mut r)
                .into_iter()
                .enumerate()
                .map(|(i, p)| {
                    let path = scratch.join(format!("{i}.seg"));
                    p.segment.write_to(&mut std::io::BufWriter::new(std::fs::File::create(&path).unwrap())).unwrap();
                    path
                })
                .collect();
            let to = scratch.join("merged");
            phase("runs", || {
                let (bytes, written, held) = end_build(&runs, what, number(5) << 20, &scratch, &to);
                format!("bytes\t{bytes}\twritten\t{written}\theld\t{held}")
            });
            println!("merged_crc\t{:08x}", crc(&std::fs::read(&to).unwrap()));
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
