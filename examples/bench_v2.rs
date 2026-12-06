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

use bitbm25::{Agg, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, Decimal, FieldSpec, Filter, Part, Pred, Query, Schema, SchemaId, Search, Segment, SortKey, TextValue, Value, Weighting};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let docs: usize = args[2].parse().expect("a doc count");
    // a corpus shorter than <docs> is read again from the start (the ids stay distinct)
    let all: Vec<String> = BufReader::new(std::fs::File::open(&args[1])?).lines().take(docs).collect::<Result<_, _>>()?;
    let lines: Vec<String> = all.iter().cycle().take(docs).cloned().collect();
    drop(all);
    let queries: Vec<Vec<String>> = std::fs::read_to_string(&args[3])?
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(k, _)| *k == "or")
        .map(|(_, t)| t.split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect())
        .collect();
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    // columns: i % 1000; a price, numeric(12,2), narrow; i % 50000, for many groups
    let int = ColumnSpec::new(ColumnKind::Int, false);
    let schema = Schema::new(SchemaId::default(), vec![f.clone(), f], vec![int.clone(), ColumnSpec::new(ColumnKind::Numeric { scale: 2 }, false), int]);
    let price = |i: usize| Value::Numeric(Decimal::Finite { digits: (i * 7919 % 100_000) as i128, scale: 2 });
    // SEG=<file>: the two-field index read from the file, written there first if it isn't yet
    // (so instruction counts of the workloads aren't the build's)
    let build = |sparse: bool| -> std::io::Result<Vec<Part>> {
        let seg = std::env::var("SEG").ok().filter(|_| !sparse);
        if let Some(path) = &seg {
            if std::path::Path::new(path).exists() {
                return Ok(vec![Part::new(Segment::open(path)?, None)]);
            }
        }
        let mut o = BuildOptions::default();
        o.schema = Some(schema.clone());
        let mut b = Builder::new(o)?;
        for (i, line) in lines.iter().enumerate() {
            let ws: Vec<&str> = line.split(' ').collect();
            let half = |odd: usize| ws.iter().skip(odd).step_by(2).copied().collect::<Vec<&str>>().join(" ");
            let (a, c) = (half(0), half(1));
            let second = (!sparse || i % 10 == 0).then_some(TextValue::One(&c));
            b.add_row(i as u64, &[Some(TextValue::One(&a)), second], &[Value::Int((i % 1000) as i64), price(i), Value::Int((i % 50_000) as i64)])?;
        }
        match seg {
            Some(path) => {
                b.write_to(&mut std::io::BufWriter::new(std::fs::File::create(&path)?))?;
                Ok(vec![Part::new(Segment::open(&path)?, None)])
            }
            None => Ok(vec![Part::new(b.finish()?, None)]),
        }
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
    // ORDER BY the column (ties: i % 1000) LIMIT 10: with the LIMIT as a hint (top_k), and without
    // it under an Incremental Sort, which pulls the cursor until the 10th row's group of the column
    // ends, and one row past it
    if std::env::var("ONLY").map_or(true, |o| o.contains("ordered")) {
        let by = vec![SortKey::Column { col: 0, desc: false, nulls_first: false }];
        let searches: Vec<Search> = queries.iter().filter_map(|q| Search::new(two.clone(), leaf(0, q)).and_then(|s| s.order(by.clone())).ok()).collect();
        let group_pull = |s: &Search| -> std::io::Result<usize> {
            let (mut cur, mut n, mut tenth) = (s.clone().cursor(), 0, None);
            while let Some(h) = cur.next() {
                h?;
                n += 1;
                let key = cur.tuple().map(|t| t.keys[0].clone());
                match n {
                    10 => tenth = key,
                    _ if n > 10 && key != tenth => break, // the row past the group
                    _ => {}
                }
            }
            Ok(n)
        };
        for s in &searches {
            std::hint::black_box((s.top_k(10)?, group_pull(s)?)); // warm
        }
        let passes: usize = std::env::var("LOOP").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
        let (mut hinted, mut pulled, mut rows) = (Vec::new(), Vec::new(), 0);
        let mut pairs = Vec::new(); // (hinted, pulled, rows, matches) per query, for the heaviest
        for s in searches.iter().cycle().take(searches.len() * passes) {
            let t0 = Instant::now();
            std::hint::black_box(s.top_k(10)?);
            hinted.push(t0.elapsed().as_secs_f64() * 1e3);
            let t0 = Instant::now();
            let n = group_pull(s)?;
            rows += n;
            pulled.push(t0.elapsed().as_secs_f64() * 1e3);
            pairs.push((hinted[hinted.len() - 1], pulled[pulled.len() - 1], n, s.count(&mut AllVisible)?));
        }
        for (name, ms) in [("ordered/limit10-hinted", &mut hinted), ("ordered/limit10-group-pull", &mut pulled)] {
            let mean = ms.iter().sum::<f64>() / ms.len() as f64;
            ms.sort_by(f64::total_cmp);
            println!("{name:<24} {:>5} queries {:>10.3} ms mean  p50 {:>8.3} ms  p99 {:>8.3} ms", ms.len(), mean, ms[ms.len() / 2], ms[(ms.len() - 1) * 99 / 100]);
        }
        println!("ordered/limit10-group-pull rows pulled per query {:.1}", rows as f64 / pulled.len() as f64);
        // queries like 0b's gate case (about 80k of 500k rows match)
        let band: Vec<_> = pairs.iter().filter(|p| (50_000..=120_000).contains(&p.3)).collect();
        if !band.is_empty() {
            let (h, p) = band.iter().fold((0.0, 0.0), |a, x| (a.0 + x.0, a.1 + x.1));
            let n = band.iter().map(|x| x.2).sum::<usize>() as f64 / band.len() as f64;
            println!("ordered/50k-120k matches: {} runs, hinted {:.3} ms, group pull {:.3} ms ({:.2}x), {n:.0} rows pulled", band.len(), h / band.len() as f64, p / band.len() as f64, p / h);
        }
        pairs.sort_by(|a, b| b.3.cmp(&a.3));
        for (h, p, n, m) in pairs.iter().take(5) {
            println!("ordered/heaviest: {m} matches, hinted {h:.3} ms, group pull {p:.3} ms ({:.2}x) for {n} rows", p / h);
        }
    }
    // covered numeric (narrow): a filter, IN, an order, aggregates, and many groups
    let price_lt = |v: i128| Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Lt, value: Value::Numeric(Decimal::Finite { digits: v, scale: 2 }) });
    time("covered/price<100.00", &two, &|q| Pred::And(vec![leaf(0, q), price_lt(10_000)]))?;
    let list: Vec<Value<'static>> = (0..20).map(|k| Value::Numeric(Decimal::Finite { digits: k * 4_999, scale: 2 })).collect();
    time("covered/price-in", &two, &|q| Pred::And(vec![leaf(0, q), Pred::Filter(Filter::In { col: 1, values: list.clone() })]))?;
    let aggregate = |name: &str, aggs: &[Agg], group_by: &[u16], ordered: bool| -> std::io::Result<()> {
        if std::env::var("ONLY").is_ok_and(|o| !name.contains(&o)) {
            return Ok(());
        }
        let passes: usize = std::env::var("LOOP").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
        let by = vec![SortKey::Column { col: 1, desc: false, nulls_first: false }];
        let t0 = Instant::now();
        let mut n = 0;
        for q in queries.iter().cycle().take(queries.len() * passes) {
            let s = Search::new(two.clone(), leaf(0, q))?;
            n += match ordered {
                true => s.order(by.clone())?.top_k(10)?.len(),
                false => s.aggregate(aggs, group_by, &mut AllVisible)?.groups.len(),
            };
        }
        let ms = t0.elapsed().as_secs_f64() * 1e3 / (queries.len() * passes) as f64;
        println!("{name:<24} {:>5} queries {ms:>10.3} ms mean  ({n} results)", queries.len() * passes);
        Ok(())
    };
    aggregate("covered/order-by-price", &[], &[], true)?;
    aggregate("covered/sum-min-max", &[Agg::Sum(1), Agg::Min(1), Agg::Max(1), Agg::Count(Some(1)), Agg::Avg(1)], &[], false)?;
    aggregate("covered/group-by-int", &[Agg::Sum(1), Agg::Count(None)], &[2], false)?;
    aggregate("covered/group-by-price", &[Agg::Count(None)], &[1], false)?;
    if std::env::var("ONLY").is_ok_and(|o| o.contains("ordered") || o.contains("covered")) {
        return Ok(());
    }
    // the sparse index only when its workload runs
    if std::env::var("ONLY").map_or(true, |o| "sparse-field".contains(&o)) {
        let sparse = build(true)?;
        time("sparse-field", &sparse, &|q| leaf(1, q))?;
    }
    let filter = |v: i64| Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(v) });
    time("filtered/leaf-and-int<100", &two, &|q| Pred::And(vec![leaf(0, q), filter(100)]))?;
    time("filtered/leaf-and-int<1000", &two, &|q| Pred::And(vec![leaf(0, q), filter(1000)]))?;
    // the same words as one leaf, and as one leaf per word (OR) on one field
    time("one-field/or-of-leaves", &two, &|q| Pred::Or(q.iter().map(|w| leaf(0, std::slice::from_ref(w))).collect()))?;
    time("one-field/and-leaf", &two, &|q| Pred::Leaf { field: 0, query: Query::And(q.iter().cloned().map(Query::Term).collect()), weight: Weighting::Bm25 })?;
    time("one-field/and-of-leaves", &two, &|q| Pred::And(q.iter().map(|w| leaf(0, std::slice::from_ref(w))).collect()))?;
    Ok(())
}
