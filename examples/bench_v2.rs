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
//! aggregates (GROUP BY keyword, two keys, date_bin, count(DISTINCT), percentile_cont, moments),
//! facets beside a top 10, and array and range filters. `PLAIN=1` builds every column PLAIN (the
//! encodings' baseline); `ONLY=<substring>` runs the matching workloads only.

use std::io::{BufRead, BufReader};
use std::time::Instant;

use std::borrow::Cow;

use bitbm25::{Agg, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, Decimal, FieldSpec, Filter, GroupKey, Part, PositionGaps, Pred, Query, RangeFlags, RangeOp, RangeValue, Schema, SchemaId, Search, Segment, SortKey, TextValue, TinqlOptions, Value, Weighting};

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

/// Instructions this process has executed in user space so far (Linux): a hardware counter through
/// `perf_event_open`, or, under `bench/det/measure`'s callgrind counter (no PMU, as in most cloud
/// VMs), callgrind's own count, read back from a dump. None where neither is there.
#[cfg(target_os = "linux")]
fn instructions() -> Option<u64> {
    linux_counter::read()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn instructions() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
mod linux_counter {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::sync::Mutex;

    enum Source {
        Perf(std::fs::File),
        /// callgrind's dump file name and the count of the dumps read so far
        Callgrind { out: String, dumps: u32, total: u64 },
        Nothing,
    }

    static SOURCE: Mutex<Option<Source>> = Mutex::new(None);

    pub fn read() -> Option<u64> {
        let mut s = SOURCE.lock().unwrap();
        match s.get_or_insert_with(open) {
            Source::Perf(f) => {
                let mut v = [0u8; 8];
                f.read_exact(&mut v).ok()?;
                Some(u64::from_ne_bytes(v))
            }
            Source::Callgrind { out, dumps, total } => {
                // count up to here, then stop counting while the dump is read
                // SAFETY: valgrind client requests (a no-op outside valgrind)
                unsafe {
                    client_request(0, [CG_DUMP_STATS, 0, 0, 0, 0, 0]);
                    client_request(0, [CG_TOGGLE_COLLECT, 0, 0, 0, 0, 0]);
                }
                *dumps += 1;
                let text = std::fs::read_to_string(format!("{out}.{dumps}")).ok();
                let n = text.as_deref().and_then(|t| {
                    let line = |key: &str| t.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.trim().split(' ').next()?.parse::<u64>().ok());
                    line("summary:").or_else(|| line("totals:"))
                });
                // SAFETY: as above
                unsafe { client_request(0, [CG_TOGGLE_COLLECT, 0, 0, 0, 0, 0]) };
                *total += n?;
                Some(*total)
            }
            Source::Nothing => None,
        }
    }

    fn open() -> Source {
        if let Some(out) = std::env::var("DET_CALLGRIND_OUT").ok().filter(|_| running_on_valgrind()) {
            return Source::Callgrind { out, dumps: 0, total: 0 };
        }
        perf().map_or(Source::Nothing, Source::Perf)
    }

    extern "C" {
        fn syscall(num: i64, ...) -> i64;
    }

    #[cfg(target_arch = "x86_64")]
    const SYS_PERF_EVENT_OPEN: i64 = 298;
    #[cfg(target_arch = "aarch64")]
    const SYS_PERF_EVENT_OPEN: i64 = 241;

    /// A user-space instruction counter on this process (and threads it starts later), counting.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn perf() -> Option<std::fs::File> {
        // perf_event_attr, its first 64 bytes (PERF_ATTR_SIZE_VER0): type, size, config, then the
        // flag word at byte 40: inherit (bit 1), exclude_kernel (bit 5), exclude_hv (bit 6)
        let mut attr = [0u64; 8];
        attr[0] = 64 << 32; // type PERF_TYPE_HARDWARE (0), size 64
        attr[1] = 1; // PERF_COUNT_HW_INSTRUCTIONS
        attr[5] = (1 << 1) | (1 << 5) | (1 << 6);
        // SAFETY: perf_event_open(attr, pid 0 = this process, cpu -1 = any, no group, flags 8 = CLOEXEC)
        let fd = unsafe { syscall(SYS_PERF_EVENT_OPEN, attr.as_ptr(), 0i32, -1i32, -1i32, 8u64) };
        // SAFETY: a new descriptor, owned by the File from here
        (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd as i32) })
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn perf() -> Option<std::fs::File> {
        None
    }

    const RUNNING_ON_VALGRIND: u64 = 0x1001;
    const CG_DUMP_STATS: u64 = 0x4354_0000; // VG_USERREQ_TOOL_BASE('C', 'T')
    const CG_TOGGLE_COLLECT: u64 = 0x4354_0002;

    fn running_on_valgrind() -> bool {
        // SAFETY: a client request with no pointer arguments
        unsafe { client_request(0, [RUNNING_ON_VALGRIND, 0, 0, 0, 0, 0]) != 0 }
    }

    /// valgrind's client request (valgrind.h's amd64 magic sequence): `default` outside valgrind.
    #[cfg(target_arch = "x86_64")]
    unsafe fn client_request(default: u64, args: [u64; 6]) -> u64 {
        let result: u64;
        // SAFETY: the four rotations of rdi add up to 128 bits (rdi unchanged) and xchg rbx, rbx
        // changes nothing; valgrind recognises the sequence and reads args through rax
        unsafe {
            std::arch::asm!(
                "rol rdi, 3", "rol rdi, 13", "rol rdi, 61", "rol rdi, 51", "xchg rbx, rbx",
                in("rax") args.as_ptr(),
                inout("rdx") default => result,
                inout("rdi") 0u64 => _,
                options(nostack),
            );
        }
        result
    }

    #[cfg(not(target_arch = "x86_64"))]
    unsafe fn client_request(default: u64, _args: [u64; 6]) -> u64 {
        default
    }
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
    let agg = |name: &str, aggs: &[Agg], keys: &[GroupKey]| -> std::io::Result<()> {
        if only(name) {
            return Ok(());
        }
        std::hint::black_box(all.aggregate_by(aggs, keys, usize::MAX, &mut AllVisible)?);
        let before = instructions();
        let t0 = std::time::Instant::now();
        for _ in 0..reps {
            std::hint::black_box(all.aggregate_by(aggs, keys, usize::MAX, &mut AllVisible)?);
        }
        let secs = t0.elapsed().as_secs_f64();
        if let (Some(a), Some(b)) = (before, instructions()) {
            println!("instructions\t{name}/agg\t{}", b - a);
        }
        println!("{name:<32} agg    {reps:>5} runs    {:>10.1} qps", reps as f64 / secs);
        Ok(())
    };
    agg("covered/count", &[Agg::Count(None)], &[])?;
    agg("covered/one-key-sum", &[Agg::Count(None), Agg::Sum(4)], &[GroupKey::Column(0)])?;
    agg("covered/group-keyword", &[Agg::Count(None)], &[GroupKey::Column(5)])?;
    agg("covered/two-keys", &[Agg::Count(None), Agg::Avg(3)], &[GroupKey::Column(5), GroupKey::Column(0)])?;
    agg("covered/date-bin", &[Agg::Count(None)], &[GroupKey::DateBin { col: 2, stride_us: 1440 * MINUTE, origin_us: 0 }])?;
    agg("covered/count-distinct", &[Agg::CountDistinct(1)], &[])?;
    agg("covered/percentile-cont", &[Agg::Percentile { col: 3, fractions: vec![0.5, 0.9, 0.99], cont: true }], &[])?;
    agg("covered/moments", &[Agg::Moments(4)], &[])?;
    agg("covered/facet-tags", &[Agg::Facet(6)], &[])?;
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

struct NoThreshold;
impl bitbm25::SharedThreshold for NoThreshold {
    fn get(&self) -> Option<bitbm25::SortTuple> {
        None
    }
}
