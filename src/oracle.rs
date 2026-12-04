//! The brute-force reference the engine is checked against, and the random corpora and queries
//! the checks use. Public behind the `oracle` feature so hosts' tests can use the same reference.
//!
//! Scores are BM25 in f64 with statistics over every row given, excluded rows included; results
//! hold only matching rows that are not excluded.

use std::collections::{HashMap, HashSet};

use std::io;

use crate::{Analyzer, Params, Query, Search};

/// Every matching, unexcluded row of `rows` (id, text, excluded) as (id, score): score descending,
/// then id ascending. Statistics (N, df, average length) count every row, excluded ones too.
pub fn score(rows: &[(u64, &str, bool)], q: &Query, p: Params, a: &Analyzer) -> Vec<(u64, f64)> {
    let live: Vec<(u64, &str, bool)> = rows.iter().map(|r| (r.0, r.1, !r.2)).collect();
    let mut out = brute_rows(&live, q, p, a);
    out.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
    out
}

/// `s.top_k(k)` scoring every match instead of stopping early: the same answer, slowly.
#[cfg(feature = "oracle")]
pub fn top_k_exhaustive(s: &Search, k: usize) -> io::Result<Vec<(u64, f32)>> {
    s.exhaustive(k)
}

/// The CRC32 of each data section of `s`, by name, as it would be written: what the tests pin so
/// a format change can't move today's one-field bytes unnoticed.
#[cfg(feature = "oracle")]
#[doc(hidden)]
pub fn section_crcs(s: &crate::Segment) -> Vec<(&'static str, u32)> {
    const NAMES: [&str; 7] = ["lexicon heads", "lexicon", "postings", "lengths", "ids", "block length classes", "positions"];
    NAMES.into_iter().zip(s.index().sections()).map(|(n, b)| (n, crc32fast::hash(b))).collect()
}

/// Whether `got`, a top-k answer, agrees with `want` (from `score`) under the contract's rule:
/// each score within 1e-5 of the reference (relative, floor 1.0), as many hits as there are (up
/// to k), and every hit among the true top k with scores inside the tolerance treated as ties.
pub fn check_ranking(got: &[(u64, f32)], want: &[(u64, f64)], k: usize) -> Result<(), String> {
    let tol = |s: f64| 1e-5 * s.abs().max(1.0);
    if got.len() != want.len().min(k) {
        return Err(format!("{} hits, want {}", got.len(), want.len().min(k)));
    }
    let by_id: HashMap<u64, f64> = want.iter().copied().collect();
    let Some(kth) = want.get(got.len().wrapping_sub(1)).map(|w| w.1) else { return Ok(()) };
    for (i, &(id, s)) in got.iter().enumerate() {
        let Some(&w) = by_id.get(&id) else { return Err(format!("hit {i}: id {id} doesn't match")) };
        if (s as f64 - w).abs() > tol(w) {
            return Err(format!("hit {i}: id {id} scores {s}, want {w}"));
        }
        if w < kth - tol(kth) {
            return Err(format!("hit {i}: id {id} scores {w}, below the k-th score {kth}"));
        }
        if i > 0 && (s > got[i - 1].1 || (s == got[i - 1].1 && id < got[i - 1].0)) {
            return Err(format!("hit {i}: out of order"));
        }
    }
    Ok(())
}

/// Deterministic Zipf-ish corpus: small vocabulary so terms are dense, enough rows for many blocks.
pub fn corpus(n: usize, seed: u64, max_len: u64) -> Vec<String> {
    let mut s = seed;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    (0..n)
        .map(|_| {
            let len = 3 + next() % max_len;
            (0..len)
                .map(|_| {
                    let r = (next() % 10_000) as f64 / 10_000.0;
                    format!("t{}", (r * r * r * 300.0) as u32) // skew toward low ids
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Exhaustive reference over (id, doc, live) rows: statistics count every row, results only live
/// ones. A row matches by `Query::matches`; it scores the positive terms it contains.
pub(crate) fn brute_rows(rows: &[(u64, &str, bool)], q: &Query, p: Params, analyzer: &Analyzer) -> Vec<(u64, f64)> {
    let positive = q.positive_terms();
    let owned: Vec<Vec<String>> = rows.iter().map(|r| analyzer.terms(r.1)).collect();
    let toks = &owned;
    let toks: Vec<Vec<&str>> = toks.iter().map(|t| t.iter().map(String::as_str).collect()).collect();
    let n = rows.len() as f64;
    let avgdl = toks.iter().map(|t| t.len() as f64).sum::<f64>() / n;
    let mut dfs: HashMap<&str, f64> = HashMap::new();
    for d in &toks {
        for t in d.iter().collect::<HashSet<_>>() {
            *dfs.entry(*t).or_default() += 1.0;
        }
    }
    let df = |t: &str| dfs.get(t).copied().unwrap_or(0.0);
    let mut out = Vec::new();
    for ((r, d), terms) in rows.iter().zip(&toks).zip(&owned) {
        if !r.2 || !q.matches(terms) {
            continue;
        }
        let score: f64 = positive
            .iter()
            .map(|t| {
                let tf = d.iter().filter(|x| *x == t).count() as f64;
                let idf = (1.0 + (n - df(t) + 0.5) / (df(t) + 0.5)).ln();
                idf * tf * (p.k1 + 1.0) / (tf + p.k1 * (1.0 - p.b + p.b * d.len() as f64 / avgdl))
            })
            .sum();
        out.push((r.0, score));
    }
    out
}

/// A random query over t0..t300 (skewed toward common terms, like `corpus`) that passes
/// `Query::check`: NOTs only inside ANDs, which always keep a positive child.
pub fn random_query(seed: u64, depth: u32) -> Query {
    fn gen(s: &mut u64, depth: u32) -> Query {
        let mut next = || {
            *s ^= *s << 13;
            *s ^= *s >> 7;
            *s ^= *s << 17;
            *s
        };
        let r = next();
        let mut term = || {
            let x = (next() % 1000) as f64 / 1000.0;
            format!("t{}", (x * x * x * 300.0) as u32)
        };
        if depth == 0 || r % 3 == 0 {
            // a term, or now and then a phrase of two or three (common ones do occur in a row)
            return match r % 4 {
                0 => Query::Phrase((0..2 + r / 4 % 2).map(|_| term()).collect()),
                _ => Query::Term(term()),
            };
        }
        let (n, negate, or) = (1 + next() % 3, next() % 2 == 0, r % 2 == 0);
        let mut kids: Vec<Query> = (0..n).map(|_| gen(s, depth - 1)).collect();
        if or {
            return Query::Or(kids);
        }
        if negate {
            kids.push(Query::Not(Box::new(gen(s, depth - 1))));
        }
        Query::And(kids)
    }
    let mut s = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    gen(&mut s, depth)
}

#[cfg(test)]
/// Edit distance by the textbook table. With `swaps`, exchanging two neighbours that are not
/// edited again is one edit.
pub(crate) fn edits(a: &[char], b: &[char], swaps: bool) -> usize {
    let mut d = vec![vec![0; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            d[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let swapped = swaps && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1];
                let step = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + (a[i - 1] != b[j - 1]) as usize);
                if swapped { step.min(d[i - 2][j - 2] + 1) } else { step }
            };
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
/// Whether the wildcard `pattern` matches `text`, by trying every way it could.
pub(crate) fn wild(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => (0..=text.len()).any(|n| wild(rest, &text[n..])),
        Some((c, rest)) => text.split_first().is_some_and(|(t, text)| (*c == '?' || c == t) && wild(rest, text)),
    }
}

