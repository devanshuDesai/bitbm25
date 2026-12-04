//! Analysis speed per analyzer: tokens per second, and the bytes of a segment built with it.
//!
//!   analysis_bench <corpus.txt> <docs> <analyzer text form>...
//!
//! For each form: one untimed pass, then the median of three timed passes of `for_each_token`
//! over the first <docs> lines; then a segment build (no positions) with that analyzer.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use bitbm25::{Analyzer, BuildOptions, Builder};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let docs: usize = args[2].parse().expect("a doc count");
    let lines: Vec<String> = BufReader::new(std::fs::File::open(&args[1])?).lines().take(docs).collect::<Result<_, _>>()?;
    let bytes: usize = lines.iter().map(String::len).sum();
    println!("form\ttokens\tMB/s\tMtokens/s\tsegment_bytes\tbuild_s");
    for form in &args[3..] {
        let a: Analyzer = form.parse()?;
        let pass = || {
            let mut n = 0u64;
            for l in &lines {
                a.for_each_token(l, |_, _, _| n += 1);
            }
            n
        };
        let tokens = pass();
        let mut times: Vec<f64> = (0..3)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(pass());
                t.elapsed().as_secs_f64()
            })
            .collect();
        times.sort_by(f64::total_cmp);
        let s = times[1];
        let mut o = BuildOptions::default();
        (o.analyzer, o.positions) = (a.clone(), false);
        let t = Instant::now();
        let mut b = Builder::new(o)?;
        for (i, l) in lines.iter().enumerate() {
            b.add(i as u64, l)?;
        }
        let mut out = Vec::new();
        b.write_to(&mut out)?;
        let build = t.elapsed().as_secs_f64();
        println!("{form}\t{tokens}\t{:.1}\t{:.2}\t{}\t{build:.2}", bytes as f64 / s / 1e6, tokens as f64 / s / 1e6, out.len());
    }
    Ok(())
}
