//! The engine gate's one instrument (foundation plan, Task 15). It uses only API that `main` before
//! the parity foundation also has, so the same file builds against the baseline and the candidate.
//!
//!   bench build <corpus.txt> <docs> <out.seg> [nopos]   index the first <docs> lines (whitespace
//!                                                       analyzer); prints build seconds and bytes
//!   bench run <seg> <queries.tsv> <dump.tsv>             open the segment from bytes and verify it, as
//!                                                       the extension does; one untimed pass, then
//!                                                       every query's top-10 and count latency
//!                                                       (best of $REPS passes, default 1),
//!                                                       appended to <dump> as kind, mode, query, ms
//!
//! Query lines are `kind<TAB>words`, kind `or`, `and` or `phrase`.

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::time::Instant;

use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, Part, Query, Search, Segment};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("build") => {
            let limit: usize = args[3].parse().expect("a doc count");
            let mut o = BuildOptions::default();
            // BENCH_ANALYZER: an analyzer text form, so the gate can time other analyzers' builds
            let analyzer = std::env::var("BENCH_ANALYZER").map_or_else(|_| Ok(Analyzer::whitespace()), |s| s.parse())?;
            (o.analyzer, o.positions) = (analyzer, args.get(5).is_none_or(|a| a != "nopos"));
            let t0 = Instant::now();
            let mut b = Builder::new(o)?;
            for (i, line) in BufReader::with_capacity(1 << 20, std::fs::File::open(&args[2])?).lines().take(limit).enumerate() {
                b.add(i as u64, &line?)?;
            }
            let mut out = std::io::BufWriter::new(std::fs::File::create(&args[4])?);
            let info = b.write_to(&mut out)?;
            out.flush()?;
            println!("build_seconds\t{:.3}\nbytes\t{}\nrows\t{}", t0.elapsed().as_secs_f64(), info.bytes, info.rows);
        }
        Some("run") => run(&args[2], &args[3], &args[4])?,
        _ => eprintln!("usage: bench build|run ... (see the file header)"),
    }
    Ok(())
}

/// The file's bytes in an 8-aligned buffer, as a host holds a segment.
struct Aligned(Vec<u64>, usize);

impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the words hold at least .1 initialised bytes
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), self.1) }
    }
}

fn run(seg: &str, queries: &str, dump: &str) -> std::io::Result<()> {
    let bytes = std::fs::read(seg)?;
    let mut words = vec![0u64; bytes.len().div_ceil(8)];
    // SAFETY: the words hold at least bytes.len() bytes
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), bytes.len()) }.copy_from_slice(&bytes);
    let len = bytes.len();
    drop(bytes);
    let segment = Segment::from_bytes(Arc::new(Aligned(words, len)))?;
    segment.verify()?;
    let parts = vec![Part::new(segment, None)];
    let mut sets: Vec<(String, Vec<Query>)> = Vec::new();
    for line in std::fs::read_to_string(queries)?.lines() {
        let Some((kind, text)) = line.split_once('\t') else { continue };
        let ws: Vec<String> = text.split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect();
        let q = match kind {
            "or" => Query::Or(ws.into_iter().map(Query::Term).collect()),
            "and" => Query::And(ws.into_iter().map(Query::Term).collect()),
            "phrase" => Query::Phrase(ws),
            _ => continue,
        };
        match sets.iter_mut().find(|s| s.0 == kind) {
            Some(s) => s.1.push(q),
            None => sets.push((kind.to_string(), vec![q])),
        }
    }
    let searches: Vec<(String, Vec<Search>)> = sets.into_iter().map(|(k, qs)| (k, qs.into_iter().filter_map(|q| Search::new(parts.clone(), q).ok()).collect())).collect();
    // one untimed pass: page cache and allocator warm
    for (_, ss) in &searches {
        for s in ss {
            std::hint::black_box(s.top_k(10)?);
            std::hint::black_box(s.count(&mut AllVisible)?);
        }
    }
    // each query's best of REPS passes (default 1): a microsecond query timed once is mostly noise
    let reps: usize = std::env::var("REPS").ok().and_then(|r| r.parse().ok()).unwrap_or(1);
    let mut out = String::new();
    for (kind, ss) in &searches {
        for mode in ["top10", "count"] {
            for (i, s) in ss.iter().enumerate() {
                let mut best = f64::INFINITY;
                for _ in 0..reps {
                    let t0 = Instant::now();
                    if mode == "top10" {
                        std::hint::black_box(s.top_k(10)?);
                    } else {
                        std::hint::black_box(s.count(&mut AllVisible)?);
                    }
                    best = best.min(t0.elapsed().as_secs_f64() * 1e3);
                }
                out.push_str(&format!("{kind}\t{mode}\t{i}\t{best:.6}\n"));
            }
        }
    }
    std::fs::OpenOptions::new().create(true).append(true).open(dump)?.write_all(out.as_bytes())
}
