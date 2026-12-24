//! The parity foundation's new workloads (candidate only, not paired with a baseline): two text
//! fields, a sparse field, and a filtered top-k, over a prefix of a corpus.
//!
//!   bench_v2 <corpus.txt> <docs> <queries.tsv>
//!
//! Each line's words go round-robin to two fields (the order field gets the first and third and
//! ...); the sparse index keeps field 1 on every tenth row only; every row has an Int column
//! `i % 1000`. Prints qps and p99 per workload, one timed pass after an untimed one, and each
//! workload's instructions (`instructions<TAB>name/mode<TAB>n`, macOS).
//!
//! Then the query language's workloads (piece 1+2), on a one-field index with positions over the
//! same rows: TINQL built from each query's words (w0, w1, ...), a query skipped where it has too
//! few words; then query shape's (piece 3, `qs-*`): boosts, a constant score, AT LEAST.
//!
//! Covering (piece 7): a second index with eight covered columns (int, bigint, timestamptz,
//! float8, numeric(12,2), keyword, keyword[], tstzrange) runs filtered and column-ordered top-k,
//! aggregates (GROUP BY keyword, two keys, date_bin, count(DISTINCT), percentile_cont, moments, a
//! FILTER, half the rows' visibility asked about),
//! facets beside a top 10, and array and range filters. `PLAIN=1` builds every column PLAIN (the
//! encodings' baseline); `ONLY=<substring>` runs the matching workloads only. `ONLY=covered` stops
//! before this second index: `ONLY=vered/` runs every `covered/` workload of both. `NEED=1` prints
//! the memory each whole-index aggregate needs (`need<TAB>name<TAB>bytes`) instead of timing it;
//! `SPILL=<bytes>` runs each within that budget, on the disk where it needs more.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use std::borrow::Cow;

use bitbm25::{Agg, AggOutput, Aggregated, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, Decimal, FieldSpec, Filter, GroupKey, Part, PositionGaps, Pred, Query, RangeFlags, RangeOp, RangeValue, Schema, SchemaId, Search, Segment, SortKey, TapeId, Tapes, TextValue, TinqlOptions, Value, Visibility, Weighting};

/// Instructions this process has retired so far (macOS `proc_pid_rusage`, `ri_instructions`).
#[cfg(target_os = "macos")]
fn instructions() -> Option<u64> {
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    }
    let mut info = [0u64; 64]; // rusage_info_v4 is 296 bytes; its ri_instructions is word 31
    // SAFETY: the buffer is larger than rusage_info_v4 (flavor 4)
    let ok = unsafe { proc_pid_rusage(std::process::id() as i32, 4, info.as_mut_ptr()) } == 0;
    ok.then_some(info[31])
}

#[cfg(not(target_os = "macos"))]
fn instructions() -> Option<u64> {
    None
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    bitbm25::force_plain_columns(std::env::var("PLAIN").is_ok_and(|p| p == "1"));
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
            let before = instructions();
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
            if let (Some(a), Some(b)) = (before, instructions()) {
                println!("instructions\t{name}/{mode}\t{}", b - a);
            }
            let qps = ms.len() as f64 / ms.iter().sum::<f64>() * 1e3;
            ms.sort_by(f64::total_cmp);
            let per = match (before, instructions()) {
                (Some(a), Some(b)) if !ms.is_empty() => format!("  {:>12.0} instr/query", (b - a) as f64 / ms.len() as f64),
                _ => String::new(),
            };
            println!("{name:<24} {mode:<6} {:>5} queries {qps:>10.1} qps  p99 {:>8.3} ms{per}", ms.len(), ms[(ms.len().max(1) - 1) * 99 / 100]);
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
        let (before, t0) = (instructions(), Instant::now());
        let mut n = 0;
        for q in queries.iter().cycle().take(queries.len() * passes) {
            let s = Search::new(two.clone(), leaf(0, q))?;
            n += match ordered {
                true => s.order(by.clone())?.top_k(10)?.len(),
                false => s.aggregate(aggs, group_by, &mut AllVisible)?.groups.len(),
            };
        }
        let ms = t0.elapsed().as_secs_f64() * 1e3 / (queries.len() * passes) as f64;
        if let (Some(a), Some(b)) = (before, instructions()) {
            println!("instructions\t{name}/mean\t{}", b - a);
        }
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
    drop(two);

    // TINQL workloads: one field, positions on, every row whole
    let one = {
        let mut o = BuildOptions::default();
        (o.analyzer, o.positions) = (Analyzer::whitespace(), true);
        let mut b = Builder::new(o)?;
        for (i, line) in lines.iter().enumerate() {
            b.add(i as u64, line)?;
        }
        vec![Part::new(b.finish()?, None)]
    };
    let tinql = |name: &str, make: &dyn Fn(&[String]) -> Option<String>| -> std::io::Result<()> {
        let parse = |text: String| Query::parse_tin_field(&Analyzer::whitespace(), PositionGaps::Collapse, &text, &TinqlOptions::default());
        let opts = { let mut o = TinqlOptions::default(); o.fuzzy_transpositions = true; o };
        let parse_t = |text: String| Query::parse_tin_field(&Analyzer::whitespace(), PositionGaps::Collapse, &text, &opts);
        let fuzzy = name.contains('~');
        time(name, &one, &|q| {
            // a query with too few words gets a field that doesn't exist, so the workload skips it
            match make(q).and_then(|t| if fuzzy { parse_t(t).ok() } else { parse(t).ok() }) {
                Some(query) => Pred::Leaf { field: 0, query, weight: Weighting::Bm25 },
                None => Pred::Leaf { field: 999, query: Query::Or(vec![]), weight: Weighting::Bm25 },
            }
        })
    };
    let w = |q: &[String], n: usize| (q.len() >= n).then(|| q[..n].to_vec());
    let head = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let tail = |s: &str, n: usize| { let c: Vec<char> = s.chars().collect(); c[c.len().saturating_sub(n)..].iter().collect::<String>() };
    tinql("tin/phrase2", &|q| w(q, 2).map(|w| format!("\"{} {}\"", w[0], w[1])))?;
    tinql("tin/phrase3", &|q| w(q, 3).map(|w| format!("\"{} {} {}\"", w[0], w[1], w[2])))?;
    tinql("tin/slop2", &|q| w(q, 2).map(|w| format!("\"{} {}\"~2", w[0], w[1])))?;
    tinql("tin/near5", &|q| w(q, 2).map(|w| format!("{} NEAR/5 {}", w[0], w[1])))?;
    tinql("tin/then0-then3", &|q| w(q, 3).map(|w| format!("{} THEN/0 {} THEN/3 {}", w[0], w[1], w[2])))?;
    tinql("tin/near10-in-first100", &|q| w(q, 2).map(|w| format!("({} NEAR/10 {}) IN FIRST 100 WORDS", w[0], w[1])))?;
    tinql("tin/enclosed-by-near20", &|q| w(q, 3).map(|w| format!("{} ENCLOSED BY ({} NEAR/20 {})", w[0], w[1], w[2])))?;
    tinql("tin/phrase-prefix", &|q| w(q, 2).filter(|w| w[1].chars().count() >= 3).map(|w| format!("\"{} [{}*]\"", w[0], head(&w[1], 3))))?;
    tinql("tin/prefix4", &|q| w(q, 1).filter(|w| w[0].chars().count() >= 4).map(|w| format!("{}*", head(&w[0], 4))))?;
    tinql("tin/suffix3", &|q| w(q, 1).filter(|w| w[0].chars().count() >= 3).map(|w| format!("*{}", tail(&w[0], 3))))?;
    tinql("tin/matches", &|q| w(q, 1).filter(|w| w[0].chars().count() >= 3).map(|w| { let c: Vec<char> = w[0].chars().collect(); format!("MATCHES {}{}?{}", c[..1].iter().collect::<String>(), c[1], c[2..].iter().collect::<String>()) }))?;
    tinql("tin/range", &|q| w(q, 1).map(|w| { let mut hi: Vec<char> = w[0].chars().collect(); let last = hi.len() - 1; hi[last] = char::from_u32(hi[last] as u32 + 1).unwrap_or(hi[last]); format!("{} TO {}", w[0], hi.iter().collect::<String>()) }))?;
    tinql("tin/fuzzy2~", &|q| w(q, 1).filter(|w| w[0].chars().count() >= 4).map(|w| format!("{}~2", w[0])))?;
    tinql("tin/a*", &|q| w(q, 1).map(|w| format!("{}*", head(&w[0], 1))))?;
    tinql("tin/a*-and-b*", &|q| w(q, 2).map(|w| format!("{}* {}*", head(&w[0], 1), head(&w[1], 1))))?; // the same rows without positions
    tinql("tin/a*-near3-b*", &|q| w(q, 2).map(|w| format!("{}* NEAR/3 {}*", head(&w[0], 1), head(&w[1], 1))))?;
    tinql("tin/near5-chain-within30", &|q| w(q, 4).map(|w| format!("({} NEAR/5 {} NEAR/5 {} NEAR/5 {}) WITHIN 30", w[0], w[1], w[2], w[3])))?;
    // gap-read Unordered over a list: its disjoint form has one Ordered per order of the children
    tinql("tin/allof5-near10", &|q| w(q, 4).map(|w| format!("ALL OF [{} {} {} {} {}] NEAR/10 {}", w[0], w[1], w[2], w[3], q[q.len() - 1], w[0])))?;
    tinql("tin/allof4-within20", &|q| w(q, 4).map(|w| format!("(ALL OF [{} {} {} {}]) WITHIN 20", w[0], w[1], w[2], w[3])))?;
    tinql("tin/list5-near10-list3", &|q| w(q, 4).map(|w| format!("[{} {} {}] NEAR/10 [{} {}]", w[0], w[1], w[2], w[3], q[q.len() - 1])))?;

    // query shape's workloads (piece 3): each text read as one leaf, with its weighting
    let qs = |name: &str, make: &dyn Fn(&[String]) -> Option<String>| -> std::io::Result<()> {
        let parse = |text: String| Query::parse_tin_leaf(&Analyzer::whitespace(), PositionGaps::Collapse, &text, &TinqlOptions::default());
        time(name, &one, &|q| match make(q).and_then(|t| parse(t).ok()) {
            Some((query, weight)) => Pred::Leaf { field: 0, query, weight },
            None => Pred::Leaf { field: 999, query: Query::Or(vec![]), weight: Weighting::Bm25 },
        })
    };
    let list = |w: &[String]| w.join(" ");
    qs("qs-boost/w0^2-w1", &|q| w(q, 2).map(|w| format!("{}^2 {}", w[0], w[1])))?;
    qs("qs-boost/(w0-w1)^-0.5", &|q| w(q, 2).map(|w| format!("({} {})^-0.5", w[0], w[1])))?;
    qs("qs-const/w0^=1", &|q| w(q, 1).map(|w| format!("{}^=1", w[0])))?;
    qs("qs-atleast/2-of-4", &|q| w(q, 4).map(|w| format!("AT LEAST 2 OF [{}]", list(&w))))?;
    qs("qs-atleast/3-of-8", &|q| w(q, 8).map(|w| format!("AT LEAST 3 OF [{}]", list(&w))))?;
    qs("qs-atleast/2-of-3-near10", &|q| w(q, 4).map(|w| format!("(AT LEAST 2 OF [{} {} {}]) NEAR/10 {}", w[0], w[1], w[2], w[3])))?;
    // the comparison shapes, within head (the branch point lacks this piece's workloads)
    qs("qs-cmp/w0-w1", &|q| w(q, 2).map(|w| format!("{} {}", w[0], w[1])))?;
    qs("qs-cmp/w0", &|q| w(q, 1).map(|w| w[0].clone()))?;
    qs("qs-cmp/or4", &|q| w(q, 4).map(|w| w.join(" OR ")))?;
    covering(&lines, &queries)
}

/// Piece 7's workloads over eight covered columns, timed as `run` times its closure: once per
/// query, or once for a whole-index aggregate (`AGG_REPS` times, default 20).
fn covering(lines: &[String], queries: &[Vec<String>]) -> std::io::Result<()> {
    let kinds = [
        (ColumnKind::Int, false),                                       // 0 int: i % 1000
        (ColumnKind::Int, false),                                       // 1 bigint: a large id-like value
        (ColumnKind::TimestampTz, false),                               // 2 timestamptz: one a minute
        (ColumnKind::Float, false),                                     // 3 float8: a price
        (ColumnKind::Numeric { scale: 2 }, false),                      // 4 numeric(12,2)
        (ColumnKind::Keyword, false),                                   // 5 keyword: one of 50 categories
        (ColumnKind::Keyword, true),                                    // 6 keyword[]: up to 3 of 200 tags
        (ColumnKind::Range(Box::new(ColumnKind::TimestampTz)), false), // 7 tstzrange: an hour or two
    ];
    let schema = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect());
    let mut o = BuildOptions::default();
    o.schema = Some(schema);
    let t0 = std::time::Instant::now();
    let before = instructions();
    let mut b = Builder::new(o)?;
    let kw = |s: String| Value::Keyword(Cow::Owned(s.into_bytes()));
    const MINUTE: i64 = 60_000_000;
    for (i, line) in lines.iter().enumerate() {
        let i64_ = i as i64;
        let tags = (0..i % 4).map(|k| kw(format!("tag{}", (i * 7 + k * 13) % 200))).collect();
        let at = 820_000_000 * 1_000_000 + i64_ * MINUTE;
        let during = RangeValue { lower: Value::Time(at), upper: Value::Time(at + (1 + i64_ % 2) * 60 * MINUTE), flags: RangeFlags { lower_inc: true, ..Default::default() } };
        let values = [
            Value::Int(i64_ % 1000),
            Value::Int(1_000_000_007 * i64_ % 9_000_000_000_000),
            Value::Time(at),
            Value::Float((i % 997) as f64 * 0.25),
            Value::Numeric(Decimal::Finite { digits: (i as i128 * 37) % 1_000_000, scale: 2 }),
            kw(format!("cat{}", i % 50)),
            Value::Multi(Cow::Owned(tags)),
            Value::Range(Box::new(during)),
        ];
        b.add_row(i as u64, &[Some(TextValue::One(line))], &values)?;
    }
    let seg = b.finish()?;
    let built = instructions();
    println!("covered build {:.3} s, {} bytes", t0.elapsed().as_secs_f64(), seg.info().bytes);
    if let (Some(a), Some(b)) = (before, built) {
        println!("instructions\tcovered/build\t{}", b - a);
    }
    println!("bytes\tcovered\t{}", seg.info().bytes);
    let parts = vec![Part::new(seg, None)];
    let only = |name: &str| std::env::var("ONLY").is_ok_and(|o| !name.contains(&o));
    let leaf = |q: &[String]| Pred::Leaf { field: 0, query: Query::Or(q.iter().cloned().map(Query::Term).collect()), weight: Weighting::Bm25 };
    // per query: top 10 (bounded, by the search's order) and count
    let per_query = |name: &str, make: &dyn Fn(&[String]) -> Pred, order: Option<Vec<SortKey>>| -> std::io::Result<()> {
        if only(name) {
            return Ok(());
        }
        let searches: Vec<Search> = queries.iter().filter_map(|q| Search::new(parts.clone(), make(q)).ok()).collect();
        let top = |s: &Search| -> std::io::Result<usize> {
            Ok(match &order {
                None => s.top_k(10)?.len(),
                Some(k) => s.clone().order(k.clone())?.bounded(10, std::sync::Arc::new(NoThreshold)).take(10).count(),
            })
        };
        for s in &searches {
            std::hint::black_box(top(s)?);
        }
        for mode in ["top10", "count"] {
            let before = instructions();
            let t0 = std::time::Instant::now();
            for s in &searches {
                if mode == "top10" {
                    std::hint::black_box(top(s)?);
                } else {
                    std::hint::black_box(s.count(&mut AllVisible)?);
                }
            }
            let secs = t0.elapsed().as_secs_f64();
            if let (Some(a), Some(b)) = (before, instructions()) {
                println!("instructions\t{name}/{mode}\t{}", b - a);
            }
            println!("{name:<32} {mode:<6} {:>5} queries {:>10.1} qps", searches.len(), searches.len() as f64 / secs);
        }
        Ok(())
    };
    let cmp = |col: u16, op: CmpOp, value: Value<'static>| Pred::Filter(Filter::Cmp { col, op, value });
    per_query("covered/int<100", &|q| Pred::And(vec![leaf(q), cmp(0, CmpOp::Lt, Value::Int(100))]), None)?;
    let day = 820_000_000 * 1_000_000 + 1440 * MINUTE * 30;
    per_query("covered/ts-range", &|q| Pred::And(vec![leaf(q), cmp(2, CmpOp::Ge, Value::Time(day)), cmp(2, CmpOp::Lt, Value::Time(day + 1440 * MINUTE * 20))]), None)?;
    per_query("covered/keyword-in", &|q| Pred::And(vec![leaf(q), Pred::Filter(Filter::In { col: 5, values: vec![kw("cat3".into()), kw("cat17".into()), kw("cat41".into())] })]), None)?;
    per_query("covered/order-by-ts", &leaf, Some(vec![SortKey::Column { col: 2, desc: true, nulls_first: false }]))?;
    per_query("covered/order-by-price", &|q| Pred::And(vec![leaf(q), cmp(3, CmpOp::Lt, Value::Float(100.0))]), Some(vec![SortKey::Column { col: 3, desc: false, nulls_first: false }]))?;
    per_query("covered/tag-any", &|q| Pred::And(vec![leaf(q), cmp(6, CmpOp::Eq, kw("tag7".into()))]), None)?;
    per_query("covered/tags-overlap", &|q| Pred::And(vec![leaf(q), Pred::Filter(Filter::RangeOp { col: 6, op: RangeOp::Overlaps, value: Value::Multi(Cow::Owned(vec![kw("tag7".into()), kw("tag99".into())])) })]), None)?;
    let window = Value::Range(Box::new(RangeValue { lower: Value::Time(day), upper: Value::Time(day + 1440 * MINUTE), flags: RangeFlags { lower_inc: true, ..Default::default() } }));
    per_query("covered/during-overlaps", &|q| Pred::And(vec![leaf(q), Pred::Filter(Filter::RangeOp { col: 7, op: RangeOp::Overlaps, value: window.clone() })]), None)?;
    per_query("covered/order-by-during", &leaf, Some(vec![SortKey::Column { col: 7, desc: false, nulls_first: false }]))?;
    // whole-index aggregates, and facets beside each query's top 10
    let reps: usize = std::env::var("AGG_REPS").ok().and_then(|n| n.parse().ok()).unwrap_or(20);
    let all = Search::new(parts.clone(), Pred::True)?;
    let agg_seen = |name: &str, aggs: &[Agg], keys: &[GroupKey], run: &dyn Fn(&[Agg], &[GroupKey], usize) -> std::io::Result<AggOutput>| -> std::io::Result<()> {
        if only(name) {
            return Ok(());
        }
        std::hint::black_box(run(aggs, keys, usize::MAX)?);
        if std::env::var("NEED").is_ok_and(|n| n == "1") {
            // the least budget it fits, found by halving
            let (mut no, mut yes) = (0, 1usize << 32);
            while yes - no > 1 {
                let mid = no + (yes - no) / 2;
                if run(aggs, keys, mid).is_ok() { yes = mid } else { no = mid }
            }
            println!("need\t{name}\t{yes}");
            return Ok(());
        }
        if let Some(budget) = std::env::var("SPILL").ok().and_then(|b| b.parse().ok()) {
            return spilled(name, reps, &all, aggs, keys, budget);
        }
        let before = instructions();
        let t0 = std::time::Instant::now();
        for _ in 0..reps {
            std::hint::black_box(run(aggs, keys, usize::MAX)?);
        }
        let secs = t0.elapsed().as_secs_f64();
        if let (Some(a), Some(b)) = (before, instructions()) {
            println!("instructions\t{name}/agg\t{}", b - a);
        }
        println!("{name:<32} agg    {reps:>5} runs    {:>10.1} qps", reps as f64 / secs);
        Ok(())
    };
    let agg = |name: &str, aggs: &[Agg], keys: &[GroupKey]| agg_seen(name, aggs, keys, &|aggs, keys, budget| all.aggregate_by(aggs, keys, budget, &mut AllVisible));
    agg("covered/count", &[Agg::Count(None)], &[])?;
    agg("covered/one-key-sum", &[Agg::Count(None), Agg::Sum(4)], &[GroupKey::Column(0)])?;
    agg("covered/group-keyword", &[Agg::Count(None)], &[GroupKey::Column(5)])?;
    agg("covered/two-keys", &[Agg::Count(None), Agg::Avg(3)], &[GroupKey::Column(5), GroupKey::Column(0)])?;
    agg("covered/date-bin", &[Agg::Count(None)], &[GroupKey::DateBin { col: 2, stride_us: 1440 * MINUTE, origin_us: 0 }])?;
    agg("covered/count-distinct", &[Agg::CountDistinct(1)], &[])?;
    agg("covered/percentile-cont", &[Agg::Percentile { col: 3, fractions: vec![0.5, 0.9, 0.99], cont: true }], &[])?;
    agg("covered/moments", &[Agg::Moments(4)], &[])?;
    agg("covered/facet-tags", &[Agg::Facet(6)], &[])?;
    let cheap = Pred::Filter(Filter::Cmp { col: 3, op: CmpOp::Lt, value: Value::Float(100.0) });
    agg("covered/filtered-sum", &[Agg::Count(None), Agg::Filtered(Box::new(Agg::Sum(4)), cheap)], &[GroupKey::Column(5)])?;
    agg_seen("covered/half-visible-sum", &[Agg::Count(None), Agg::Sum(4)], &[GroupKey::Column(5)], &|aggs, keys, budget| all.aggregate_by(aggs, keys, budget, &mut HalfVisible))?;
    // facets beside a top 10: the window path's engine work (an aggregate, then the bounded top 10)
    if !only("covered/facets-top10") {
        let searches: Vec<Search> = queries.iter().filter_map(|q| Search::new(parts.clone(), leaf(q)).ok()).collect();
        let before = instructions();
        let t0 = std::time::Instant::now();
        for s in &searches {
            std::hint::black_box(s.aggregate_by(&[Agg::Count(None), Agg::Facet(5)], &[], usize::MAX, &mut AllVisible)?);
            std::hint::black_box(s.top_k(10)?);
        }
        let secs = t0.elapsed().as_secs_f64();
        if let (Some(a), Some(b)) = (before, instructions()) {
            println!("instructions\tcovered/facets-top10/top10\t{}", b - a);
        }
        println!("{:<32} top10  {:>5} queries {:>10.1} qps", "covered/facets-top10", searches.len(), searches.len() as f64 / secs);
    }
    Ok(())
}

/// One aggregate within `budget` bytes, on the disk where it passes them: its instructions, its time
/// and what it wrote, a run.
fn spilled(name: &str, reps: usize, all: &Search, aggs: &[Agg], keys: &[GroupKey], budget: usize) -> std::io::Result<()> {
    let (before, t0) = (instructions(), Instant::now());
    let (mut last, mut groups) = (None, 0);
    for _ in 0..reps {
        let mut tapes = FileTapes { dir: std::env::temp_dir().join(format!("bitbm25-bench-{}", std::process::id())), tapes: Vec::new() };
        std::fs::create_dir_all(&tapes.dir)?;
        groups = match all.aggregate_spilling(aggs, keys, budget, &mut AllVisible, &mut tapes)? {
            Aggregated::Whole(out) => std::hint::black_box(out).groups.len(),
            Aggregated::Parts(mut parts) => {
                let mut n = 0;
                while let Some(g) = parts.next_group(&mut tapes)? {
                    std::hint::black_box(g);
                    n += 1;
                }
                last = parts.spilled();
                n
            }
        };
        std::fs::remove_dir_all(&tapes.dir)?;
    }
    let ms = t0.elapsed().as_secs_f64() * 1e3 / reps as f64;
    let n = before.zip(instructions()).map_or(0, |(a, b)| (b - a) / reps as u64);
    let s = last.unwrap_or_default();
    println!("spill\t{name}\t{budget} bytes\t{groups} groups\t{n} instructions\t{ms:.2} ms\t{} tapes read\t{} levels\t{} bytes written\t{} bytes held", s.batches, s.levels, s.written, s.peak);
    Ok(())
}

/// Tapes as files, each with a buffer of 8 KiB.
struct FileTapes {
    dir: std::path::PathBuf,
    tapes: Vec<Option<FileTape>>,
}

enum FileTape {
    Write(std::io::BufWriter<std::fs::File>),
    Read(BufReader<std::fs::File>),
}

impl FileTapes {
    fn path(&self, t: TapeId) -> std::path::PathBuf {
        self.dir.join(t.0.to_string())
    }
}

impl Tapes for FileTapes {
    fn buffer(&self) -> usize {
        8 << 10
    }

    fn create(&mut self) -> std::io::Result<TapeId> {
        let t = TapeId(self.tapes.len() as u32);
        let file = std::fs::File::create(self.path(t))?;
        self.tapes.push(Some(FileTape::Write(std::io::BufWriter::with_capacity(8 << 10, file))));
        Ok(t)
    }

    fn write(&mut self, t: TapeId, bytes: &[u8]) -> std::io::Result<()> {
        match &mut self.tapes[t.0 as usize] {
            Some(FileTape::Write(w)) => std::io::Write::write_all(w, bytes),
            _ => unreachable!("written before it is rewound"),
        }
    }

    fn rewind(&mut self, t: TapeId, _: bool) -> std::io::Result<()> {
        if let Some(FileTape::Write(w)) = &mut self.tapes[t.0 as usize] {
            std::io::Write::flush(w)?;
        }
        self.tapes[t.0 as usize] = None; // opened again at the first read
        Ok(())
    }

    fn read(&mut self, t: TapeId, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.tapes[t.0 as usize].is_none() {
            self.tapes[t.0 as usize] = Some(FileTape::Read(BufReader::with_capacity(8 << 10, std::fs::File::open(self.path(t))?)));
        }
        let Some(FileTape::Read(r)) = &mut self.tapes[t.0 as usize] else { unreachable!("read after it is rewound") };
        let mut n = 0;
        while n < buf.len() {
            match std::io::Read::read(r, &mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }

    fn close(&mut self, t: TapeId) {
        self.tapes[t.0 as usize] = None;
        std::fs::remove_file(self.path(t)).expect("a tape's file");
    }
}

/// Every row is visible, and every other run of 1,024 ids must be asked about row by row, as the
/// rows of a heap whose pages are half all-visible.
struct HalfVisible;
impl Visibility for HalfVisible {
    fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
        ids.start() >> 10 == ids.end() >> 10 && ids.start() >> 10 & 1 == 0
    }
    fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
        Ok(ids.len() as u64)
    }
    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> std::io::Result<()> {
        out.clear();
        out.resize(ids.len(), true);
        Ok(())
    }
}

struct NoThreshold;
impl bitbm25::SharedThreshold for NoThreshold {
    fn get(&self) -> Option<bitbm25::SortTuple> {
        None
    }
}
