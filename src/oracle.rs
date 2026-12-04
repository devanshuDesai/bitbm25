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


// ---- Contract v2: predicates, orders and aggregates, evaluated row by row from the spec's text.

use std::cmp::Ordering;

use crate::value::{pg_cmp, pg_eq, range_op};
use crate::{Agg, AggOutput, AggState, BigSum, CmpOp, Decimal, Filter, Group, Pred, RangeOp, Schema, SortKey, Sum, TextValue, Value, Weighting};

/// One row for the reference: its id, each text field's value (array elements; one element for
/// a plain string; `None` is NULL), each covered column's value, and whether it is excluded.
#[derive(Clone, Debug)]
pub struct Row {
    pub id: u64,
    pub texts: Vec<Option<Vec<String>>>,
    pub values: Vec<Value<'static>>,
    pub excluded: bool,
}

/// SQL's three truth values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tv {
    T,
    F,
    U,
}

impl Tv {
    fn of(b: bool) -> Tv {
        if b { Tv::T } else { Tv::F }
    }
    fn and(self, o: Tv) -> Tv {
        match (self, o) {
            (Tv::F, _) | (_, Tv::F) => Tv::F,
            (Tv::T, Tv::T) => Tv::T,
            _ => Tv::U,
        }
    }
    fn or(self, o: Tv) -> Tv {
        match (self, o) {
            (Tv::T, _) | (_, Tv::T) => Tv::T,
            (Tv::F, Tv::F) => Tv::F,
            _ => Tv::U,
        }
    }
    fn not(self) -> Tv {
        match self {
            Tv::T => Tv::F,
            Tv::F => Tv::T,
            Tv::U => Tv::U,
        }
    }
}

/// One field of every row, analyzed: per row its terms with positions (None if NULL), and the
/// field's statistics over every row given, excluded ones included.
struct FieldRows {
    rows: Vec<Option<Vec<(String, u32)>>>,
    n: f64,
    avglen: f64,
    df: HashMap<String, f64>,
    vocab: Vec<String>,
}

impl FieldRows {
    fn new(rows: &[Row], s: &Schema, f: usize) -> FieldRows {
        let spec = &s.fields[f];
        let rows: Vec<Option<Vec<(String, u32)>>> = rows
            .iter()
            .map(|r| {
                let elements = r.texts.get(f)?.as_ref()?;
                let els: Vec<&str> = elements.iter().map(String::as_str).collect();
                let mut out = Vec::new();
                crate::analyzer::field_tokens(&spec.analyzer, spec.gaps, TextValue::Many(&els), |t, p| out.push((t.to_string(), p)));
                Some(out)
            })
            .collect();
        let present: Vec<&Vec<(String, u32)>> = rows.iter().flatten().collect();
        let n = present.len() as f64;
        let total: f64 = present.iter().map(|t| t.len() as f64).sum();
        let mut df: HashMap<String, f64> = HashMap::new();
        for t in &present {
            for term in t.iter().map(|x| x.0.as_str()).collect::<HashSet<_>>() {
                *df.entry(term.to_string()).or_default() += 1.0;
            }
        }
        let mut vocab: Vec<String> = df.keys().cloned().collect();
        vocab.sort();
        FieldRows { rows, n, avglen: (total / n.max(1.0)).max(f64::MIN_POSITIVE), df, vocab }
    }
}

/// `q` with each pattern replaced by the OR of the field's terms it matches, as a search expands it.
fn expand_in(q: &Query, vocab: &[String]) -> Query {
    match q {
        Query::Term(_) | Query::Phrase(_) => q.clone(),
        Query::And(qs) => Query::And(qs.iter().map(|q| expand_in(q, vocab)).collect()),
        Query::Or(qs) => Query::Or(qs.iter().map(|q| expand_in(q, vocab)).collect()),
        Query::Not(q) => Query::Not(Box::new(expand_in(q, vocab))),
        pattern => {
            let mut p = pattern.pattern().expect("a checked query").expect("a pattern node");
            Query::Or(vocab.iter().filter(|t| p.matches(t.as_bytes())).map(|t| Query::Term(t.clone())).collect())
        }
    }
}

/// Whether a row's terms (with positions) match `q`, patterns already expanded.
fn row_matches(q: &Query, terms: &[(String, u32)]) -> bool {
    match q {
        Query::Term(t) => terms.iter().any(|x| &x.0 == t),
        Query::Phrase(ts) => {
            let at = |t: &String, p: u32| terms.iter().any(|x| &x.0 == t && x.1 == p);
            !ts.is_empty() && terms.iter().filter(|x| x.0 == ts[0]).any(|x| ts.iter().enumerate().all(|(k, t)| at(t, x.1 + k as u32)))
        }
        Query::And(qs) => !qs.is_empty() && qs.iter().all(|q| row_matches(q, terms)),
        Query::Or(qs) => qs.iter().any(|q| row_matches(q, terms)),
        Query::Not(q) => !row_matches(q, terms),
        _ => unreachable!("patterns are expanded first"),
    }
}

/// Everything about one search the reference computes once.
struct Eval<'a> {
    rows: &'a [Row],
    s: &'a Schema,
    fields: Vec<FieldRows>,
}

impl<'a> Eval<'a> {
    fn new(rows: &'a [Row], s: &'a Schema) -> Eval<'a> {
        Eval { rows, s, fields: (0..s.fields.len()).map(|f| FieldRows::new(rows, s, f)).collect() }
    }

    /// A leaf's truth for row `i`, and its score when TRUE.
    fn leaf(&self, i: usize, field: u16, query: &Query, weight: Weighting) -> (Tv, f64) {
        let Some(fr) = self.fields.get(field as usize) else { return (Tv::U, 0.0) };
        let Some(terms) = &fr.rows[i] else { return (Tv::U, 0.0) };
        let q = expand_in(query, &fr.vocab);
        if !row_matches(&q, terms) {
            return (Tv::F, 0.0);
        }
        let score = match weight {
            Weighting::Constant(c) => c as f64,
            _ => {
                let p = self.s.fields[field as usize].params;
                let dl = terms.len() as f64;
                q.positive_terms()
                    .into_iter()
                    .map(|t| {
                        let tf = terms.iter().filter(|x| x.0 == t).count() as f64;
                        let df = fr.df.get(t).copied().unwrap_or(0.0);
                        let idf = (1.0 + (fr.n - df + 0.5) / (df + 0.5)).ln();
                        idf * tf * (p.k1 + 1.0) / (tf + p.k1 * (1.0 - p.b + p.b * dl / fr.avglen))
                    })
                    .sum()
            }
        };
        (Tv::T, score)
    }

    fn truth(&self, i: usize, p: &Pred) -> Tv {
        match p {
            Pred::Leaf { field, query, weight } => self.leaf(i, *field, query, *weight).0,
            Pred::Filter(f) => filter(f, self.rows[i].values.get(filter_col(f) as usize).unwrap_or(&Value::Null)),
            Pred::And(ps) => ps.iter().fold(Tv::T, |t, p| t.and(self.truth(i, p))),
            Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().fold(Tv::F, |t, p| t.or(self.truth(i, p))),
            Pred::Not(p) => self.truth(i, p).not(),
            Pred::True => Tv::T,
        }
    }

    /// Whether some leaf under `p` is TRUE for row `i`.
    fn holds_leaf(&self, i: usize, p: &Pred) -> bool {
        match p {
            Pred::Leaf { field, query, weight } => self.leaf(i, *field, query, *weight).0 == Tv::T,
            Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().any(|p| self.holds_leaf(i, p)),
            Pred::Not(p) => self.holds_leaf(i, p),
            _ => false,
        }
    }

    /// Adds row `i`'s contributions under `p` to `acc`, depth-first: every TRUE leaf wherever it
    /// sits; a dis-max adds the best of its children that hold a TRUE leaf, each scored apart.
    fn score(&self, i: usize, p: &Pred, acc: &mut f64) {
        match p {
            Pred::Leaf { field, query, weight } => {
                if let (Tv::T, s) = self.leaf(i, *field, query, *weight) {
                    *acc += s;
                }
            }
            Pred::And(ps) | Pred::Or(ps) => ps.iter().for_each(|p| self.score(i, p, acc)),
            Pred::Not(p) => self.score(i, p, acc),
            Pred::DisMax(ps) => {
                let best = ps
                    .iter()
                    .filter(|p| self.holds_leaf(i, p))
                    .map(|p| {
                        let mut a = 0.0;
                        self.score(i, p, &mut a);
                        a
                    })
                    .reduce(f64::max);
                if let Some(b) = best {
                    *acc += b;
                }
            }
            Pred::Filter(_) | Pred::True => {}
        }
    }

    /// The unexcluded rows where `pred` is TRUE, with their scores, in row order.
    fn matches(&self, pred: &Pred) -> Vec<(usize, f64)> {
        (0..self.rows.len())
            .filter(|&i| !self.rows[i].excluded && self.truth(i, pred) == Tv::T)
            .map(|i| {
                let mut acc = 0.0;
                self.score(i, pred, &mut acc);
                (i, acc)
            })
            .collect()
    }
}

fn filter_col(f: &Filter) -> u16 {
    match f {
        Filter::Cmp { col, .. } | Filter::In { col, .. } | Filter::Prefix { col, .. } | Filter::RangeOp { col, .. } => *col,
        Filter::IsNull(col) => *col,
    }
}

/// `v op c` for one non-NULL scalar value, NULL constants UNKNOWN.
fn cmp_one(v: &Value, op: CmpOp, c: &Value) -> Tv {
    let Some(o) = pg_cmp(v, c) else { return Tv::U };
    Tv::of(match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::Ne => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::Le => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        CmpOp::Ge => o != Ordering::Less,
    })
}

/// `test` over a row value: a scalar directly; an array as `= ANY` (TRUE if an element is,
/// else UNKNOWN if one is NULL or UNKNOWN, else FALSE; an empty array FALSE).
fn any(v: &Value, test: &dyn Fn(&Value) -> Tv) -> Tv {
    match v {
        Value::Null => Tv::U,
        Value::Multi(els) => els.iter().fold(Tv::F, |t, e| t.or(if *e == Value::Null { Tv::U } else { test(e) })),
        v => test(v),
    }
}

/// A filter's truth for a row whose column holds `v`, from the spec's frozen table.
fn filter(f: &Filter, v: &Value) -> Tv {
    match f {
        Filter::IsNull(_) => Tv::of(*v == Value::Null),
        Filter::Cmp { op, value, .. } => any(v, &|e| cmp_one(e, *op, value)),
        Filter::In { values, .. } if values.is_empty() => Tv::F,
        Filter::In { values, .. } => any(v, &|e| values.iter().fold(Tv::F, |t, c| t.or(cmp_one(e, CmpOp::Eq, c)))),
        Filter::Prefix { prefix, .. } => any(v, &|e| match e {
            Value::Keyword(k) => Tv::of(k.starts_with(prefix)),
            _ => Tv::U,
        }),
        Filter::RangeOp { op: RangeOp::Overlaps, value: Value::Multi(arg), .. } => match v {
            Value::Null => Tv::U,
            // arrayoverlap: NULL elements on either side are skipped
            Value::Multi(els) => Tv::of(els.iter().any(|e| *e != Value::Null && arg.iter().any(|a| pg_eq(e, a)))),
            _ => Tv::U,
        },
        Filter::RangeOp { op, value, .. } => match v {
            Value::Null => Tv::U,
            Value::Range(r) if *value != Value::Null => Tv::of(range_op(*op, r, value)),
            _ => Tv::U,
        },
    }
}

/// `a` against `b` under one sort key (scores given apart), NULLs placed as the key says.
fn key_cmp(k: &SortKey, a: (&Row, f64), b: (&Row, f64)) -> Ordering {
    match *k {
        SortKey::Score => b.1.total_cmp(&a.1),
        SortKey::Column { col, desc, nulls_first } => {
            let get = |r: &Row| r.values.get(col as usize).cloned().unwrap_or(Value::Null);
            match (get(a.0), get(b.0)) {
                (Value::Null, Value::Null) => Ordering::Equal,
                (Value::Null, _) => if nulls_first { Ordering::Less } else { Ordering::Greater },
                (_, Value::Null) => if nulls_first { Ordering::Greater } else { Ordering::Less },
                (x, y) => {
                    let o = pg_cmp(&x, &y).expect("sortable values of one kind");
                    if desc { o.reverse() } else { o }
                }
            }
        }
    }
}

/// Every unexcluded row of `rows` where `pred` is TRUE, as (id, score), sorted by `order` (score
/// descending when empty), then id ascending. Statistics per text field count the rows where that
/// field is not NULL, excluded rows included.
pub fn search(rows: &[Row], s: &Schema, pred: &Pred, order: &[SortKey]) -> Vec<(u64, f64)> {
    let e = Eval::new(rows, s);
    let mut hits = e.matches(pred);
    let order = if order.is_empty() { &[SortKey::Score][..] } else { order };
    hits.sort_by(|&(i, x), &(j, y)| {
        order.iter().map(|k| key_cmp(k, (&rows[i], x), (&rows[j], y))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal).then(rows[i].id.cmp(&rows[j].id))
    });
    hits.into_iter().map(|(i, sc)| (rows[i].id, sc)).collect()
}

/// A signed big integer: sign and little-endian u32 limbs, no high zero limbs.
#[derive(Clone, Debug, Default)]
struct Big {
    neg: bool,
    mag: Vec<u32>,
}

impl Big {
    fn mag_add(a: &[u32], b: &[u32]) -> Vec<u32> {
        let (mut out, mut carry) = (Vec::with_capacity(a.len().max(b.len()) + 1), 0u64);
        for i in 0..a.len().max(b.len()) {
            let s = *a.get(i).unwrap_or(&0) as u64 + *b.get(i).unwrap_or(&0) as u64 + carry;
            out.push(s as u32);
            carry = s >> 32;
        }
        if carry > 0 {
            out.push(carry as u32);
        }
        out
    }

    /// a - b, given |a| >= |b|.
    fn mag_sub(a: &[u32], b: &[u32]) -> Vec<u32> {
        let (mut out, mut borrow) = (Vec::with_capacity(a.len()), 0i64);
        for i in 0..a.len() {
            let mut d = a[i] as i64 - *b.get(i).unwrap_or(&0) as i64 - borrow;
            borrow = (d < 0) as i64;
            if d < 0 {
                d += 1 << 32;
            }
            out.push(d as u32);
        }
        Big::trim(out)
    }

    fn trim(mut v: Vec<u32>) -> Vec<u32> {
        while v.last() == Some(&0) {
            v.pop();
        }
        v
    }

    fn mag_cmp(a: &[u32], b: &[u32]) -> Ordering {
        a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
    }

    fn add(&mut self, o: &Big) {
        if self.neg == o.neg {
            self.mag = Big::mag_add(&self.mag, &o.mag);
        } else if Big::mag_cmp(&self.mag, &o.mag) != Ordering::Less {
            self.mag = Big::mag_sub(&self.mag, &o.mag);
        } else {
            self.mag = Big::mag_sub(&o.mag, &self.mag);
            self.neg = o.neg;
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    fn of_i128(v: i128) -> Big {
        let m = v.unsigned_abs();
        Big { neg: v < 0, mag: Big::trim((0..4).map(|k| (m >> (32 * k)) as u32).collect()) }
    }

    fn mul_small(&mut self, k: u32) {
        let mut carry = 0u64;
        for l in &mut self.mag {
            let p = *l as u64 * k as u64 + carry;
            *l = p as u32;
            carry = p >> 32;
        }
        if carry > 0 {
            self.mag.push(carry as u32);
        }
    }

    fn shl(&mut self, bits: u32) {
        let (words, bits) = ((bits / 32) as usize, bits % 32);
        let mut out = vec![0u32; words];
        let mut carry = 0u32;
        for &l in &self.mag {
            out.push(if bits == 0 { l } else { l << bits | carry });
            carry = if bits == 0 { 0 } else { l >> (32 - bits) };
        }
        if carry > 0 {
            out.push(carry);
        }
        self.mag = Big::trim(out);
    }

    fn bits(&self) -> u32 {
        self.mag.last().map_or(0, |&top| 32 * (self.mag.len() as u32 - 1) + (32 - top.leading_zeros()))
    }

    fn bit(&self, i: u32) -> bool {
        self.mag.get((i / 32) as usize).is_some_and(|l| l >> (i % 32) & 1 == 1)
    }

    fn big_endian(&self) -> Vec<u8> {
        let mut b: Vec<u8> = self.mag.iter().rev().flat_map(|l| l.to_be_bytes()).collect();
        while b.first() == Some(&0) {
            b.remove(0);
        }
        b
    }

    /// This value times 2^-1074, rounded to the nearest f64 (ties to even).
    fn to_f64_scaled(&self) -> f64 {
        let n = self.bits();
        let v = if n <= 53 {
            let m = self.mag.iter().rev().fold(0u64, |a, &l| a << 32 | l as u64);
            m as f64 * f64::from_bits(1) // exact: below 2^53 ulps of the smallest subnormal
        } else {
            let shift = n - 53;
            let mut m = (0..53).fold(0u64, |a, k| a << 1 | self.bit(n - 1 - k) as u64);
            let half = self.bit(shift - 1);
            let rest = (0..shift - 1).any(|k| self.bit(k));
            if half && (rest || m & 1 == 1) {
                m += 1;
            }
            // m × 2^(shift − 1074), m at most 2^53
            let e = shift as i32 - 1074;
            m as f64 * 2f64.powi(e.min(1023)) * 2f64.powi((e - e.min(1023)).max(0))
        };
        if self.neg { -v } else { v }
    }
}

/// Sum state of one aggregate over one column kind.
#[derive(Clone, Debug, Default)]
struct Acc {
    count: u64,
    min: Option<(u64, Value<'static>)>,
    max: Option<(u64, Value<'static>)>,
    big: Big,
    float: bool,
    nan: u64,
    pinf: u64,
    ninf: u64,
}

impl Acc {
    fn add(&mut self, id: u64, v: &Value<'static>, scale: i16) {
        if *v == Value::Null {
            return;
        }
        self.count += 1;
        let better = |cur: &Option<(u64, Value<'static>)>, want: Ordering| cur.as_ref().is_none_or(|(_, c)| pg_cmp(v, c) == Some(want));
        if better(&self.min, Ordering::Less) {
            self.min = Some((id, v.clone()));
        }
        if better(&self.max, Ordering::Greater) {
            self.max = Some((id, v.clone()));
        }
        match *v {
            Value::Int(i) => self.big.add(&Big::of_i128(i as i128)),
            Value::Numeric(Decimal::Finite { digits, scale: s }) => {
                let mut b = Big::of_i128(digits);
                for _ in s..scale {
                    b.mul_small(10);
                }
                assert!(s <= scale, "numeric value at scale {s} above the column's {scale}");
                self.big.add(&b);
            }
            Value::Numeric(Decimal::NaN) => self.nan += 1,
            Value::Numeric(Decimal::PosInf) => self.pinf += 1,
            Value::Numeric(Decimal::NegInf) => self.ninf += 1,
            Value::Float(x) => {
                self.float = true;
                if x.is_nan() {
                    self.nan += 1;
                } else if x.is_infinite() {
                    *if x > 0.0 { &mut self.pinf } else { &mut self.ninf } += 1;
                } else if x != 0.0 {
                    // x = m × 2^e exactly, with e ≥ −1074: as an integer count of 2^-1074
                    let bits = x.to_bits();
                    let (exp, frac) = ((bits >> 52 & 0x7ff) as i32, bits & ((1 << 52) - 1));
                    let (m, e) = if exp == 0 { (frac, -1074) } else { (frac | 1 << 52, exp - 1075) };
                    let mut b = Big::of_i128(m as i128);
                    b.shl((e + 1074) as u32);
                    b.neg = x < 0.0;
                    self.big.add(&b);
                }
            }
            _ => {}
        }
    }

    fn sum(&self, scale: i16) -> Option<Sum> {
        if self.count == 0 {
            return None;
        }
        if self.float {
            let v = if self.nan > 0 || (self.pinf > 0 && self.ninf > 0) {
                f64::NAN
            } else if self.pinf > 0 {
                f64::INFINITY
            } else if self.ninf > 0 {
                f64::NEG_INFINITY
            } else {
                self.big.to_f64_scaled()
            };
            return Some(Sum::Float(v));
        }
        Some(Sum::Exact(BigSum { negative: self.big.neg, magnitude: self.big.big_endian(), scale, nan: self.nan, pos_inf: self.pinf, neg_inf: self.ninf }))
    }
}

/// The aggregates of the unexcluded rows where `pred` is TRUE, grouped by the `group_by` columns
/// (none or one), groups sorted by key (NULL last). Without `group_by` there is one group, even
/// over no rows. Integer and numeric sums are exact; float sums are exact, rounded once. Min and
/// max keep the lowest id's value among equals, as does a group's key.
pub fn aggregate(rows: &[Row], s: &Schema, pred: &Pred, aggs: &[Agg], group_by: &[u16]) -> AggOutput {
    assert!(group_by.len() <= 1, "the reference groups by one column at most");
    let e = Eval::new(rows, s);
    let mut hits: Vec<usize> = e.matches(pred).into_iter().map(|(i, _)| i).collect();
    hits.sort_by_key(|&i| rows[i].id);
    let col = |a: &Agg| match *a {
        Agg::Count(c) => c,
        Agg::Sum(c) | Agg::Min(c) | Agg::Max(c) | Agg::Avg(c) => Some(c),
    };
    let scale = |c: u16| match &s.columns[c as usize].kind {
        crate::ColumnKind::Numeric { scale } => *scale,
        _ => 0,
    };
    // groups in order of first appearance: (key, rows, one Acc per aggregate)
    let mut groups: Vec<(Value<'static>, u64, Vec<Acc>)> = Vec::new();
    if group_by.is_empty() {
        groups.push((Value::Null, 0, vec![Acc::default(); aggs.len()]));
    }
    for i in hits {
        let r = &rows[i];
        let key = group_by.first().map_or(Value::Null, |&c| r.values.get(c as usize).cloned().unwrap_or(Value::Null));
        let at = if group_by.is_empty() {
            0
        } else {
            match groups.iter().position(|g| (g.0 == Value::Null && key == Value::Null) || pg_eq(&g.0, &key)) {
                Some(at) => at,
                None => {
                    groups.push((key, 0, vec![Acc::default(); aggs.len()]));
                    groups.len() - 1
                }
            }
        };
        let g = &mut groups[at];
        g.1 += 1;
        for (a, acc) in aggs.iter().zip(&mut g.2) {
            match col(a) {
                None => acc.count += 1,
                Some(c) => acc.add(r.id, &r.values.get(c as usize).cloned().unwrap_or(Value::Null), scale(c)),
            }
        }
    }
    groups.sort_by(|a, b| match (&a.0, &b.0) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (x, y) => pg_cmp(x, y).unwrap_or(Ordering::Equal),
    });
    let groups = groups
        .into_iter()
        .map(|(key, n, accs)| Group {
            key: if group_by.is_empty() { vec![] } else { vec![key] },
            rows: n,
            states: aggs
                .iter()
                .zip(accs)
                .map(|(a, acc)| match *a {
                    Agg::Count(_) => AggState { count: acc.count, ..Default::default() },
                    Agg::Sum(c) | Agg::Avg(c) => AggState { count: acc.count, sum: acc.sum(scale(c)), ..Default::default() },
                    Agg::Min(_) => AggState { count: acc.count, min: acc.min.map(|m| m.1), ..Default::default() },
                    Agg::Max(_) => AggState { count: acc.count, max: acc.max.map(|m| m.1), ..Default::default() },
                })
                .collect(),
        })
        .collect();
    AggOutput { groups }
}

/// xorshift64, for the random generators.
fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

/// The values a column of `kind` draws from: a small domain (so equal values and ties occur)
/// and the edges of the kind.
fn domain(kind: &crate::ColumnKind) -> Vec<Value<'static>> {
    use crate::ColumnKind as K;
    let dec = |d: i128, s: i16| Value::Numeric(Decimal::Finite { digits: d, scale: s });
    match kind {
        K::Int => [i64::MIN, -3, -1, 0, 1, 2, 7, 100, i64::MAX].map(Value::Int).to_vec(),
        K::Float => [f64::NEG_INFINITY, -1.5, -0.0, 0.0, 0.5, 1.0, 2.0, 1e300, f64::INFINITY, f64::NAN, f64::MIN_POSITIVE / 4.0].map(Value::Float).to_vec(),
        K::Numeric { scale } => {
            let s = *scale;
            let mut v = vec![dec(0, s), dec(1, s), dec(-1, s), dec(25, s), dec(i128::MAX / 2, s), dec(-(i128::MAX / 2), s)];
            v.extend([Decimal::NaN, Decimal::PosInf, Decimal::NegInf].map(Value::Numeric));
            v
        }
        K::Bool => vec![Value::Bool(false), Value::Bool(true)],
        K::Uuid => vec![Value::Uuid([0; 16]), Value::Uuid([7; 16]), Value::Uuid([0xff; 16])],
        K::Date => [i32::MIN, -1, 0, 1, 9000, i32::MAX].map(Value::Date).to_vec(),
        K::Timestamp | K::TimestampTz => [i64::MIN, -1, 0, 1, 86_400_000_000, i64::MAX].map(Value::Time).to_vec(),
        K::Keyword => [&b""[..], b"a", b"ab", b"b", b"red", b"z", b"\xff", b"\xff\xff"].map(|k| Value::Keyword(std::borrow::Cow::Owned(k.to_vec()))).to_vec(),
        K::Range(inner) => {
            let pts = domain(inner);
            let mut v = vec![Value::Range(Box::new(crate::RangeValue { lower: Value::Null, upper: Value::Null, flags: crate::RangeFlags { empty: true, ..Default::default() } }))];
            for (i, a) in pts.iter().enumerate().filter(|(_, a)| !matches!(a, Value::Float(f) if f.is_nan())) {
                for b in pts[i..].iter().take(3).filter(|b| pg_cmp(a, b) != Some(Ordering::Greater)) {
                    let flags = crate::RangeFlags { lower_inc: i % 2 == 0, upper_inc: i % 3 == 0, ..Default::default() };
                    v.push(Value::Range(Box::new(crate::RangeValue { lower: a.clone(), upper: b.clone(), flags })));
                }
            }
            v.push(Value::Range(Box::new(crate::RangeValue { lower: Value::Null, upper: pts[1].clone(), flags: crate::RangeFlags { lower_inf: true, ..Default::default() } })));
            v
        }
    }
}

/// `n` random rows for `s`: ids ascending with gaps; each text field NULL a tenth of the time,
/// empty a twentieth, an array of two elements a fifth, else words of `t0..t30` (skewed toward
/// low numbers); each column NULL a tenth of the time, else from a small domain with the kind's
/// edges (arrays of up to three elements, a tenth of them NULL).
pub fn random_rows(seed: u64, s: &Schema, n: usize) -> Vec<Row> {
    let mut next = rng(seed);
    let domains: Vec<Vec<Value<'static>>> = s.columns.iter().map(|c| domain(&c.kind)).collect();
    let mut id = 0u64;
    (0..n)
        .map(|_| {
            id += 1 + next() % 3;
            let mut words = |next: &mut dyn FnMut() -> u64| {
                let len = 1 + next() % 12;
                (0..len).map(|_| format!("t{}", (((next() % 1000) as f64 / 1000.0).powi(2) * 30.0) as u32)).collect::<Vec<_>>().join(" ")
            };
            let texts = s
                .fields
                .iter()
                .map(|_| match next() % 20 {
                    0 | 1 => None,
                    2 => Some(vec![String::new()]),
                    3..=6 => Some(vec![words(&mut next), words(&mut next)]),
                    _ => Some(vec![words(&mut next)]),
                })
                .collect();
            let values = s
                .columns
                .iter()
                .zip(&domains)
                .map(|(c, d)| {
                    if next() % 10 == 0 {
                        return Value::Null;
                    }
                    let pick = |next: &mut dyn FnMut() -> u64| d[(next() % d.len() as u64) as usize].clone();
                    if c.multi {
                        let k = next() % 4;
                        Value::Multi(std::borrow::Cow::Owned((0..k).map(|_| if next() % 10 == 0 { Value::Null } else { pick(&mut next) }).collect()))
                    } else {
                        pick(&mut next)
                    }
                })
                .collect();
            Row { id, texts, values, excluded: next() % 12 == 0 }
        })
        .collect()
}

/// A random predicate over `s`: leaves (terms, phrases, ANDs and ORs of `vocab`, NOT under AND)
/// on random fields, mostly BM25, sometimes constant-scored; filters of every kind that fits each
/// column; NOT, AND, OR, dis-max and `True`, at most three levels deep.
pub fn random_pred(seed: u64, s: &Schema, vocab: &[String]) -> Pred {
    fn gen(next: &mut dyn FnMut() -> u64, s: &Schema, vocab: &[String], depth: u32) -> Pred {
        let mut word = |next: &mut dyn FnMut() -> u64| vocab[(((next() % 1000) as f64 / 1000.0).powi(2) * vocab.len() as f64) as usize].clone();
        let r = next() % 10;
        if depth == 0 || r < 4 {
            if !s.columns.is_empty() && (s.fields.is_empty() || next() % 3 == 0) {
                let col = (next() % s.columns.len() as u64) as u16;
                let spec = &s.columns[col as usize];
                let d = domain(&spec.kind);
                let pick = |next: &mut dyn FnMut() -> u64| d[(next() % d.len() as u64) as usize].clone();
                let ops = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
                return Pred::Filter(match (&spec.kind, next() % 6) {
                    (_, 0) => Filter::IsNull(col),
                    (crate::ColumnKind::Range(inner), _) if !spec.multi => {
                        let op = [RangeOp::Overlaps, RangeOp::Contains, RangeOp::ContainedBy][(next() % 3) as usize];
                        let value = if op == RangeOp::Contains && next() % 2 == 0 { domain(inner)[(next() % 3) as usize].clone() } else { pick(next) };
                        Filter::RangeOp { col, op, value }
                    }
                    (crate::ColumnKind::Range(_), _) => Filter::IsNull(col),
                    (_, 1) if spec.multi => Filter::RangeOp { col, op: RangeOp::Overlaps, value: Value::Multi(std::borrow::Cow::Owned(vec![pick(next), pick(next)])) },
                    (_, 2) => Filter::In { col, values: (0..next() % 3).map(|_| if next() % 8 == 0 { Value::Null } else { pick(next) }).collect() },
                    (crate::ColumnKind::Keyword, 3) => Filter::Prefix { col, prefix: [&b""[..], b"a", b"r", b"\xff"][(next() % 4) as usize].to_vec() },
                    _ => Filter::Cmp { col, op: ops[(next() % 6) as usize], value: if next() % 12 == 0 { Value::Null } else { pick(next) } },
                });
            }
            if s.fields.is_empty() {
                return Pred::True;
            }
            let field = (next() % s.fields.len() as u64) as u16;
            let query = match next() % 8 {
                0 => Query::Phrase(vec![word(next), word(next)]),
                1 => Query::Or(vec![Query::Term(word(next)), Query::Term(word(next)), Query::Term(word(next))]),
                2 => Query::And(vec![Query::Term(word(next)), Query::Not(Box::new(Query::Term(word(next))))]),
                3 => Query::And(vec![Query::Term(word(next)), Query::Term(word(next))]),
                _ => Query::Term(word(next)),
            };
            let weight = if next() % 6 == 0 { Weighting::Constant([2.5, 0.0, -1.0, 1e-3][(next() % 4) as usize]) } else { Weighting::Bm25 };
            return Pred::Leaf { field, query, weight };
        }
        let kids = |next: &mut dyn FnMut() -> u64| (0..2 + next() % 2).map(|_| gen(next, s, vocab, depth - 1)).collect();
        match r {
            4 | 5 => Pred::And(kids(next)),
            6 | 7 => Pred::Or(kids(next)),
            8 => Pred::DisMax(kids(next)),
            _ if next() % 4 == 0 => Pred::True,
            _ => Pred::Not(Box::new(gen(next, s, vocab, depth - 1))),
        }
    }
    let mut next = rng(seed);
    gen(&mut next, s, vocab, 3)
}

#[cfg(test)]
mod v2 {
    use super::*;

    fn fsum(xs: &[f64]) -> f64 {
        let mut a = Acc::default();
        xs.iter().for_each(|&x| a.add(0, &Value::Float(x), 0));
        match a.sum(0) {
            Some(Sum::Float(v)) => v,
            s => panic!("{s:?}"),
        }
    }

    #[test]
    fn exact_float_sums() {
        assert_eq!(fsum(&[1e308, 1e308, -1e308]), 1e308);
        assert_eq!(fsum(&[1e16, 1.0, -1e16]), 1.0);
        assert_eq!(fsum(&[0.1; 10]), 1.0);
        assert_eq!(fsum(&[f64::MIN_POSITIVE / 8.0, f64::MIN_POSITIVE / 8.0]), f64::MIN_POSITIVE / 4.0);
        assert_eq!(fsum(&[5e-324, -5e-324]), 0.0);
        assert_eq!(fsum(&[f64::MAX, -1.0]), f64::MAX);
        assert_eq!(fsum(&[0.5, 2f64.powi(-54)]), 0.5, "ties to even");
        assert_eq!(fsum(&[1.0, 2f64.powi(-53)]), 1.0, "a tie rounds to the even mantissa");
        assert_eq!(fsum(&[1.0 + 2f64.powi(-52), 2f64.powi(-53)]), 1.0 + 2f64.powi(-51));
        assert!(fsum(&[f64::INFINITY, f64::NEG_INFINITY]).is_nan());
        assert_eq!(fsum(&[f64::INFINITY, 1.0]), f64::INFINITY);
        assert_eq!(fsum(&[-2.5]), -2.5);
    }

    #[test]
    fn generators_cover_the_edges() {
        use crate::{ColumnKind as K, ColumnSpec, FieldSpec, SchemaId};
        let kinds = [K::Int, K::Float, K::Numeric { scale: 2 }, K::Keyword, K::Date, K::Range(Box::new(K::Int))];
        let mut cols: Vec<ColumnSpec> = kinds.iter().map(|k| ColumnSpec::new(k.clone(), false)).collect();
        cols.push(ColumnSpec::new(K::Int, true));
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace()); 2], cols);
        let rows = random_rows(1, &s, 2_000);
        assert!(rows.iter().any(|r| r.texts[0].is_none()) && rows.iter().any(|r| r.excluded));
        assert!(rows.iter().any(|r| matches!(r.values[1], Value::Float(f) if f.is_nan())));
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let mut matched = 0;
        for seed in 0..50 {
            let p = random_pred(seed, &s, &vocab);
            matched += !search(&rows, &s, &p, &[]).is_empty() as usize;
        }
        assert!(matched > 20, "only {matched} of 50 random predicates match anything");
    }
}
