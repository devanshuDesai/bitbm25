//! What building a search costs, with its first ten hits, for one one-field leaf: `Search::new`
//! with a bare `Query` against `Search::in_schema` with a `Pred::Leaf`, as a host runs `==>`.
//!
//!   construct <seg | corpus.txt> <docs> <queries.tsv> <mode> [passes]
//!
//! A `.seg` file is opened (its first <docs> ignored); a corpus has its first <docs> lines indexed
//! (whitespace analyzer). The `or` lines of the queries file are the leaves. Mode: `none` (only
//! the setup, for instruction-count baselines), `new`, `schema`, `new-cursor`, `schema-cursor`.
//! Prints ns per query (construction plus ten hits), over [passes] passes (default 20).

use std::sync::Arc;
use std::time::Instant;

use bitbm25::{Analyzer, BuildOptions, Builder, FieldSpec, Part, Pred, Query, Schema, Search, Segment, Weighting};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, src, docs, queries, mode, rest @ ..] = &args[..] else {
        eprintln!("usage: construct <seg | corpus.txt> <docs> <queries.tsv> <mode> [passes]");
        return Ok(());
    };
    let passes: usize = rest.first().and_then(|p| p.parse().ok()).unwrap_or(20);
    let segment = match src.ends_with(".seg") {
        true => Segment::open(src)?,
        false => {
            let mut o = BuildOptions::default();
            o.analyzer = Analyzer::whitespace();
            let mut b = Builder::new(o)?;
            for (i, line) in std::fs::read_to_string(src)?.lines().take(docs.parse().unwrap_or(10_000)).enumerate() {
                b.add(i as u64, line)?;
            }
            b.finish()?
        }
    };
    let parts = vec![Part::new(segment.clone(), None)];
    let schema = Arc::new(Schema::new(segment.info().schema, vec![FieldSpec::new(Analyzer::whitespace())], vec![]));
    let qs: Vec<Query> = std::fs::read_to_string(queries)?
        .lines()
        .filter_map(|l| l.strip_prefix("or\t"))
        .map(|t| Query::Or(t.split(' ').filter(|w| !w.is_empty()).map(|w| Query::Term(w.to_string())).collect()))
        .collect();
    let one = |q: &Query| -> std::io::Result<usize> {
        let leaf = || Pred::Leaf { field: 0, query: q.clone(), weight: Weighting::Bm25 };
        Ok(match mode.as_str() {
            "new" => Search::new(parts.clone(), q.clone())?.top_k(10)?.len(),
            "new-build" => Search::new(parts.clone(), q.clone()).map(|s| std::hint::black_box(s)).is_ok() as usize,
            "schema" => Search::in_schema(schema.clone(), parts.clone(), leaf())?.top_k(10)?.len(),
            "new-cursor" => Search::new(parts.clone(), q.clone())?.cursor().take(10).count(),
            "schema-cursor" => Search::in_schema(schema.clone(), parts.clone(), leaf())?.cursor().take(10).count(),
            _ => 0,
        })
    };
    for q in &qs {
        std::hint::black_box(one(q)?); // warm
    }
    let t0 = Instant::now();
    for _ in 0..passes {
        for q in &qs {
            std::hint::black_box(one(q)?);
        }
    }
    let ns = t0.elapsed().as_nanos() as f64 / (passes * qs.len()).max(1) as f64;
    println!("{mode}\t{} rows\t{} queries x {passes}\t{ns:.0} ns/query", segment.info().rows, qs.len());
    Ok(())
}
