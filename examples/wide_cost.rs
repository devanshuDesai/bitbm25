//! What wide numerics cost against narrow ones: the same covered workloads over a numeric(60,2)
//! column of narrow values (`narrow`) and one of wide values, past an i128 (`wide`), on one index.
//!
//!   wide_cost <corpus.txt> <docs> <queries.tsv>
//!
//! SEG=<file> keeps the built index (written there first if it isn't yet); ONLY=<substring> runs
//! the matching workloads. Prints ms per query.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use bitbm25::{Agg, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Part, Pred, Query, Schema, SchemaId, Search, Segment, SortKey, TextValue, Value, Weighting};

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
    let col = ColumnSpec::new(ColumnKind::Numeric { scale: 2 }, false);
    let schema = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![col.clone(), col]);
    // the same order of values in both: cents, and cents × 10^45 (wide)
    let cents = |i: usize| i * 7919 % 100_000;
    let narrow = |c: usize| Value::numeric_from_text(&format!("{}.{:02}", c / 100, c % 100), Some(2)).expect("a number");
    let wide = |c: usize| Value::numeric_from_text(&format!("{}{}.{:02}", c / 100 + 1, "0".repeat(45), c % 100), Some(2)).expect("a number");
    let seg = std::env::var("SEG").ok();
    let part = match &seg {
        Some(path) if std::path::Path::new(path).exists() => Part::new(Segment::open(path)?, None),
        _ => {
            let mut o = BuildOptions::default();
            (o.schema, o.analyzer) = (Some(schema.clone()), Analyzer::whitespace());
            let mut b = Builder::new(o)?;
            for (i, line) in lines.iter().enumerate() {
                b.add_row(i as u64, &[Some(TextValue::One(line))], &[narrow(cents(i)), wide(cents(i))])?;
            }
            match &seg {
                Some(path) => {
                    b.write_to(&mut std::io::BufWriter::new(std::fs::File::create(path)?))?;
                    Part::new(Segment::open(path)?, None)
                }
                None => Part::new(b.finish()?, None),
            }
        }
    };
    let leaf = |q: &[String]| Pred::Leaf { field: 0, query: Query::Or(q.iter().cloned().map(Query::Term).collect()), weight: Weighting::Bm25 };
    for (c, name, of) in [(0u16, "narrow", &narrow as &dyn Fn(usize) -> Value<'static>), (1, "wide", &wide)] {
        let lt = Pred::Filter(Filter::Cmp { col: c, op: CmpOp::Lt, value: of(10_000) });
        let inl = Pred::Filter(Filter::In { col: c, values: (0..20).map(|k| of(k * 4_999)).collect() });
        let by = vec![SortKey::Column { col: c, desc: false, nulls_first: false }];
        let work: [(&str, &dyn Fn(&Search) -> std::io::Result<usize>, Option<&Pred>); 6] = [
            ("filter<", &|s| Ok(s.count(&mut AllVisible)? as usize), Some(&lt)),
            ("in", &|s| Ok(s.count(&mut AllVisible)? as usize), Some(&inl)),
            ("order", &|s| Ok(s.clone().order(by.clone())?.top_k(10)?.len()), None),
            ("sum-min-max", &|s| Ok(s.aggregate(&[Agg::Sum(c), Agg::Min(c), Agg::Max(c), Agg::Avg(c)], &[], &mut AllVisible)?.groups.len()), None),
            ("group-by", &|s| Ok(s.aggregate(&[Agg::Count(None)], &[c], &mut AllVisible)?.groups.len()), None),
            ("top10-filter<", &|s| Ok(s.top_k(10)?.len()), Some(&lt)),
        ];
        for (w, run, filter) in work {
            let label = format!("{name}/{w}");
            if std::env::var("ONLY").is_ok_and(|o| !label.contains(&o)) {
                continue;
            }
            let t0 = Instant::now();
            let mut n = 0;
            for q in &queries {
                let p = match filter {
                    Some(f) => Pred::And(vec![leaf(q), f.clone()]),
                    None => leaf(q),
                };
                n += run(&Search::new(vec![part.clone()], p)?)?;
            }
            println!("{label:<20} {:>8.3} ms per query ({n})", t0.elapsed().as_secs_f64() * 1e3 / queries.len() as f64);
        }
    }
    Ok(())
}
