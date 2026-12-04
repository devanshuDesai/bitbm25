//! The parity foundation's new workloads (candidate only, not paired with a baseline): two text
//! fields, a sparse field, and a filtered top-k, over a prefix of a corpus.
//!
//!   bench_v2 <corpus.txt> <docs> <queries.tsv>
//!
//! Each line's words go round-robin to two fields (the order field gets the first and third and
//! ...); the sparse index keeps field 1 on every tenth row only; every row has an Int column
//! `i % 1000`. Prints qps and p99 per workload, one timed pass after an untimed one.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Part, Pred, Query, Schema, SchemaId, Search, TextValue, Value, Weighting};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let docs: usize = args[2].parse().expect("a doc count");
    let lines: Vec<String> = BufReader::new(std::fs::File::open(&args[1])?).lines().take(docs).collect::<Result<_, _>>()?;
    let queries: Vec<Vec<String>> = std::fs::read_to_string(&args[3])?
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(k, _)| *k == "or")
        .map(|(_, t)| t.split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect())
        .collect();
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    let schema = Schema::new(SchemaId::default(), vec![f.clone(), f], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    let build = |sparse: bool| -> std::io::Result<Vec<Part>> {
        let mut o = BuildOptions::default();
        o.schema = Some(schema.clone());
        let mut b = Builder::new(o)?;
        for (i, line) in lines.iter().enumerate() {
            let ws: Vec<&str> = line.split(' ').collect();
            let half = |odd: usize| ws.iter().skip(odd).step_by(2).copied().collect::<Vec<&str>>().join(" ");
            let (a, c) = (half(0), half(1));
            let second = (!sparse || i % 10 == 0).then_some(TextValue::One(&c));
            b.add_row(i as u64, &[Some(TextValue::One(&a)), second], &[Value::Int((i % 1000) as i64)])?;
        }
        Ok(vec![Part::new(b.finish()?, None)])
    };
    let leaf = |field: u16, q: &[String]| Pred::Leaf { field, query: Query::Or(q.iter().cloned().map(Query::Term).collect()), weight: Weighting::Bm25 };
    let time = |name: &str, parts: &[Part], make: &dyn Fn(&[String]) -> Pred| -> std::io::Result<()> {
        // ONLY=<substring> runs just the matching workloads; LOOP=<n> times each n passes (to profile)
        if std::env::var("ONLY").is_ok_and(|o| !name.contains(&o)) {
            return Ok(());
        }
        let passes: usize = std::env::var("LOOP").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
        let searches: Vec<Search> = queries.iter().filter_map(|q| Search::new(parts.to_vec(), make(q)).ok()).collect();
        for s in &searches {
            std::hint::black_box(s.top_k(10)?);
        }
        for mode in ["top10", "count"] {
            let mut ms: Vec<f64> = Vec::new();
            for s in searches.iter().cycle().take(searches.len() * passes) {
                let t0 = Instant::now();
                if mode == "top10" {
                    std::hint::black_box(s.top_k(10)?);
                } else {
                    std::hint::black_box(s.count(&mut AllVisible)?);
                }
                ms.push(t0.elapsed().as_secs_f64() * 1e3);
            }
            let qps = ms.len() as f64 / ms.iter().sum::<f64>() * 1e3;
            ms.sort_by(f64::total_cmp);
            println!("{name:<24} {mode:<6} {:>5} queries {qps:>10.1} qps  p99 {:>8.3} ms", ms.len(), ms[(ms.len().max(1) - 1) * 99 / 100]);
        }
        Ok(())
    };
    let two = build(false)?;
    time("two-field/order-field", &two, &|q| leaf(0, q))?;
    time("two-field/other-field", &two, &|q| leaf(1, q))?;
    time("two-field/both", &two, &|q| Pred::Or(vec![leaf(0, q), leaf(1, q)]))?;
    let sparse = build(true)?;
    time("sparse-field", &sparse, &|q| leaf(1, q))?;
    let filter = |v: i64| Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(v) });
    time("filtered/leaf-and-int<100", &two, &|q| Pred::And(vec![leaf(0, q), filter(100)]))?;
    time("filtered/leaf-and-int<1000", &two, &|q| Pred::And(vec![leaf(0, q), filter(1000)]))?;
    // the same words as one leaf, and as one leaf per word (OR) on one field
    time("one-field/or-of-leaves", &two, &|q| Pred::Or(q.iter().map(|w| leaf(0, std::slice::from_ref(w))).collect()))?;
    time("one-field/and-leaf", &two, &|q| Pred::Leaf { field: 0, query: Query::And(q.iter().cloned().map(Query::Term).collect()), weight: Weighting::Bm25 })?;
    time("one-field/and-of-leaves", &two, &|q| Pred::And(q.iter().map(|w| leaf(0, std::slice::from_ref(w))).collect()))?;
    Ok(())
}
