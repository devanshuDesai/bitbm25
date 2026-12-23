//! What comparing nothing costs a search, a filter and a build. An empty `Vec`'s address is unmapped,
//! and glibc's AVX-512 `memcmp` of no bytes there takes about 52 ns on Zen 4, against 1.6 at a mapped
//! one (`bench/merge_walk.rs empty`). `tests/empty_compares.rs` counts such calls on any machine; this
//! times them, beside the same work with nothing empty in it, which must not get slower:
//!     cargo run --release --example empty_compares -- <terms|filters|rows|keys> [rounds] [case]
//! `terms`: patterns that must look at each of 1,000,000 terms. `filters`: a keyword filter over
//! 1,000,000 rows, in a column kept as codes and in one kept as its values. `rows`: builds, merges and
//! aggregates of 200,000 rows, a quarter of them '' or none. `keys`: a map from text keys to counts,
//! as `bitbm25.facet` keeps them, ordered by `Vec<u8>` and by `cmp_keywords`' rule.
//!
//! Each line is a case: the median of the rounds in ms, half the range between the quartiles, its
//! instructions on macOS, and what it found, which two builds must agree on. `case` runs only the
//! cases whose name holds it (for `perf stat` on Linux). To compare with a commit from before this
//! file, copy it into that commit's examples/. Pin it to one quiet core.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

use bitbm25::{Agg, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Merge, Part, Pred, Query, Schema, SchemaId, Search, Segment, TextValue, Value};

#[cfg(target_os = "macos")]
fn instructions() -> u64 {
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        fn getpid() -> i32;
    }
    let mut b = [0u64; 64];
    // SAFETY: a buffer larger than rusage_info_v4 (flavor 4): the 16-byte uuid, then u64 fields,
    // ri_instructions the 30th.
    assert_eq!(unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) }, 0);
    b[2 + 29]
}
#[cfg(not(target_os = "macos"))]
fn instructions() -> u64 {
    0
}

struct Cases {
    rounds: usize,
    only: Option<String>,
}

impl Cases {
    fn time(&self, name: &str, mut f: impl FnMut() -> u64) {
        if self.only.as_ref().is_some_and(|o| !name.contains(o.as_str())) {
            return;
        }
        let found = f();
        let (mut ms, mut least) = (Vec::new(), u64::MAX);
        for _ in 0..self.rounds {
            let (i, t) = (instructions(), Instant::now());
            assert_eq!(black_box(f()), found, "{name}");
            ms.push(t.elapsed().as_secs_f64() * 1e3);
            least = least.min(instructions() - i);
        }
        ms.sort_by(f64::total_cmp);
        let n = ms.len();
        println!("{name:<34} {:>10.3} ms ±{:>7.3} {least:>14} instructions  found {found}", ms[n / 2], (ms[n * 3 / 4] - ms[n / 4]) / 2.0);
    }
}

fn count(s: &Segment, p: impl Into<Pred>) -> u64 {
    Search::new(vec![Part::new(s.clone(), None)], p).unwrap().count(&mut AllVisible).unwrap()
}

fn terms(c: &Cases) {
    let mut b = Builder::new(BuildOptions::default()).unwrap();
    for i in 0..100_000u64 {
        let words: Vec<String> = (i * 10..i * 10 + 10).map(|w| format!("a{w}foo{}", w % 7)).collect();
        b.add(i, &words.join(" ")).unwrap();
    }
    let s = b.finish().unwrap();
    let wild = |w: &str| Query::Wildcard(w.into());
    let fuzzy = |prefix| Query::Fuzzy { term: "a123456foo3".into(), distance: 1, prefix, transpositions: false };
    for (name, q) in [
        ("empty: *99999foo*", wild("*99999foo*")),
        ("empty: *99999foo3", wild("*99999foo3")),
        ("empty: a12*999foo*", wild("a12*999foo*")),
        ("empty: fuzzy, no prefix", fuzzy(0)),
        ("empty: regex .*99999foo3", Query::Regex(".*99999foo3".into())),
        ("empty: range to a1005", Query::Range { lower: None, upper: Some("a1005".into()) }),
        ("ordinary: a123*", Query::Prefix("a123".into())),
        ("ordinary: a12*999foo3", wild("a12*999foo3")),
        ("ordinary: fuzzy, prefix 2", fuzzy(2)),
        ("ordinary: regex a12.*999foo3", Query::Regex("a12.*999foo3".into())),
        ("ordinary: range a1 to a1005", Query::Range { lower: Some("a1".into()), upper: Some("a1005".into()) }),
    ] {
        c.time(name, || count(&s, q.clone()));
    }
}

/// `n` rows of a keyword column of about `kinds` values, every fourth '' if `empty`.
fn keywords(from: u64, n: u64, kinds: u64, empty: bool) -> Builder {
    let mut o = BuildOptions::default();
    o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
    let mut b = Builder::new(o).unwrap();
    for i in from..from + n {
        let k = if empty && i % 4 == 0 { Vec::new() } else { format!("k{:06}", i.wrapping_mul(2_654_435_761) % kinds).into_bytes() };
        b.add_row(i, &[Some(TextValue::One("x"))], &[Value::Keyword(Cow::Owned(k))]).unwrap();
    }
    b
}

const KINDS: [(&str, u64); 2] = [("codes", 1_000), ("values", u64::MAX)];

fn filters(c: &Cases) {
    let key = |k: &str| Value::Keyword(Cow::Owned(k.as_bytes().to_vec()));
    let cmp = |op, k: &str| Filter::Cmp { col: 0, op, value: key(k) };
    for (kind, kinds) in KINDS {
        let s = keywords(0, 1_000_000, kinds, true).finish().unwrap();
        for (name, f) in [
            ("empty: = ''", cmp(CmpOp::Eq, "")),
            ("empty: <> ''", cmp(CmpOp::Ne, "")),
            ("empty: in ('', 'z')", Filter::In { col: 0, values: vec![key(""), key("z")] }),
            ("empty: prefix ''", Filter::Prefix { col: 0, prefix: Vec::new() }),
            ("ordinary: = 'k000500'", cmp(CmpOp::Eq, "k000500")),
            ("ordinary: > 'k000500'", cmp(CmpOp::Gt, "k000500")),
            ("ordinary: in two", Filter::In { col: 0, values: vec![key("k000500"), key("k000900")] }),
            ("ordinary: prefix 'k0005'", Filter::Prefix { col: 0, prefix: b"k0005".to_vec() }),
        ] {
            c.time(&format!("{kind}, {name}"), || count(&s, Pred::Filter(f.clone())));
        }
    }
}

fn rows(c: &Cases) {
    for (what, empty) in [("empty", true), ("ordinary", false)] {
        for (kind, kinds) in KINDS {
            const N: u64 = 200_000;
            c.time(&format!("{kind}, {what}: build"), || keywords(0, N, kinds, empty).finish().unwrap().info().bytes);
            let parts: Vec<Part> = (0..2).map(|p| Part::new(keywords(p * N, N, kinds, empty).finish().unwrap(), None)).collect();
            c.time(&format!("{kind}, {what}: merge"), || Merge::new(parts.clone()).unwrap().write_to(&mut std::io::sink()).unwrap().bytes);
            for (name, agg, by) in [("min", Agg::Min(0), vec![]), ("facet", Agg::Facet(0), vec![]), ("group by", Agg::Count(None), vec![0u16])] {
                c.time(&format!("{kind}, {what}: {name}"), || {
                    let out = Search::new(parts.clone(), Pred::True).unwrap().aggregate(&[agg.clone()], &by, &mut AllVisible).unwrap();
                    format!("{out:?}").bytes().fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b.into()))
                });
            }
        }
    }
}

/// A key ordered as `bitbm25::cmp_keywords` orders it (a copy, so that this file builds beside engines
/// from before that function).
#[derive(PartialEq, Eq)]
struct Key(Vec<u8>);
impl Ord for Key {
    fn cmp(&self, o: &Key) -> std::cmp::Ordering {
        match self.0.len().min(o.0.len()) {
            0 => self.0.len().cmp(&o.0.len()),
            _ => self.0.cmp(&o.0),
        }
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, o: &Key) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

fn keys(c: &Cases) {
    for (what, empty) in [("empty", true), ("ordinary", false)] {
        let row = |i: u64| if empty && i % 4 == 0 { Vec::new() } else { format!("k{:06}", i.wrapping_mul(2_654_435_761) % 1_000).into_bytes() };
        let rows: Vec<Vec<u8>> = (0..1_000_000).map(row).collect();
        c.time(&format!("{what}: by Vec<u8>"), || {
            let mut m: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
            rows.iter().for_each(|r| *m.entry(r.clone()).or_default() += 1);
            m.values().fold(0, |h, n| h.wrapping_mul(31).wrapping_add(*n))
        });
        c.time(&format!("{what}: by cmp_keywords' rule"), || {
            let mut m: BTreeMap<Key, u64> = BTreeMap::new();
            rows.iter().for_each(|r| *m.entry(Key(r.clone())).or_default() += 1);
            m.values().fold(0, |h, n| h.wrapping_mul(31).wrapping_add(*n))
        });
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let c = Cases { rounds: a.get(2).map_or(15, |r| r.parse().expect("rounds")), only: a.get(3).cloned() };
    match a.get(1).map(String::as_str) {
        Some("terms") => terms(&c),
        Some("filters") => filters(&c),
        Some("rows") => rows(&c),
        Some("keys") => keys(&c),
        _ => panic!("usage: empty_compares <terms|filters|rows|keys> [rounds] [case]"),
    }
}
