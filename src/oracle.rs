//! The brute-force reference the engine is checked against, and the random corpora and queries
//! the checks use. Public behind the `oracle` feature so hosts' tests can use the same reference.
//!
//! Scores are BM25 in f64 with statistics over every row given, excluded rows included; results
//! hold only matching rows that are not excluded.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use std::io;

use crate::{Analyzer, Params, Query, Search};

thread_local! {
    /// This thread's lowered builder limits (position, span) and term limit; `None`: the default.
    static LIMITS: Cell<(Option<u64>, Option<u64>, Option<usize>)> = const { Cell::new((None, None, None)) };
    /// This thread's lowered limit on a row's distinct term bytes; `None`: the default.
    static TERM_BYTES: Cell<Option<u64>> = const { Cell::new(None) };
    /// The field values this thread tokenized for a row's positions (`try_field_tokens`).
    static FIELDS_TOKENIZED: Cell<u64> = const { Cell::new(0) };
    /// This thread's lowered limit on a segment's distinct terms; `None`: the default.
    static DISTINCT_TERMS: Cell<Option<u64>> = const { Cell::new(None) };
    /// The id this thread's next prepared merge writes under another: `(from, to)`.
    static MERGE_RELABEL: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    /// The values this thread ran OpenCC's conversion over (`convert=`), each a whole pass.
    static CONVERSIONS: Cell<u64> = const { Cell::new(0) };
}

/// The relabel `set_merge_relabel` set on this thread, if any (`PreparedMerge::assemble`, where the
/// output's ids are made).
pub(crate) fn merge_relabel() -> Option<(u64, u64)> {
    MERGE_RELABEL.with(Cell::get)
}

/// The twin oracles' negative control (write-path I13, I26): while set, a prepared merge this thread
/// assembles writes the row whose id is `from` under the id `to`, where its output's ids are made
/// and nowhere else; the rows' lengths, terms and statistics are untouched. The host chooses `to`
/// so the ids stay sorted and unique (an unused id between `from`'s neighbours), sets it just before
/// `assemble` and clears it (`None`) just after. Compiled only under this feature, so no other build
/// has a hook to call.
pub fn set_merge_relabel(relabel: Option<(u64, u64)>) {
    MERGE_RELABEL.with(|r| r.set(relabel));
}

/// The heap the bound charges `a`'s tokenizer alone for `text` (`heap_bound`'s
/// `Analyzer::tokenizer_heap`, past the filters' buffers): the tests hold each packaged
/// tokenizer's measured peak to it, so a constant under its tokenizer's peak fails (fixes-fr6 C2).
pub fn tokenizer_heap(a: &Analyzer, text: &str) -> u64 {
    a.tokenizer_heap(std::num::Saturating(text.len() as u64), std::num::Saturating(a.tokenized_len(text))).0
}

/// What the bound counts for one search state of a highlight's regular expression over `terms`, each
/// tested once (`heap_bound::regex_state`), and a function that tests them with a state of its own
/// and gives how many match: the tests hold its measured peak to the count.
pub fn regex_state<'t>(pattern: &str, terms: &'t [String]) -> (u64, impl FnOnce() -> usize + 't) {
    let (forward, reverse) = crate::query::regex_programs(pattern).expect("an expression that compiles");
    let compiled = Query::Regex(pattern.into()).pattern_for(crate::regexes::For::Highlight).expect("it compiles").expect("a pattern");
    let bytes = terms.iter().map(|t| t.len() as u64).sum();
    let bound = crate::heap_bound::regex_state(&forward, &reverse, std::num::Saturating(terms.len() as u64), std::num::Saturating(bytes)).0;
    (bound, move || {
        let mut state = compiled.clone();
        terms.iter().filter(|t| state.matches(t.as_bytes())).count()
    })
}

/// The most a `regex` tokenizer's search state takes, whatever its expression
/// (`heap_bound::tokenizer_state`): what the error page gives, and the tests hold it to.
pub fn regex_tokenizer_state() -> (u64, u64) {
    crate::heap_bound::tokenizer_state()
}

/// The limit on a segment's distinct terms this thread's test set (`None`: 2^32 - 1).
pub(crate) fn distinct_term_limit() -> Option<u64> {
    DISTINCT_TERMS.with(Cell::get)
}

/// Lowers the builder's limit on a segment's distinct terms to `n` for this thread, for both
/// builder paths; 0 restores 2^32 - 1, and `n` is capped there.
pub fn set_distinct_term_limit(n: u64) {
    DISTINCT_TERMS.with(|l| l.set((n != 0).then_some(n.min(u64::from(u32::MAX)))));
}

/// Counts a field value tokenized by `try_field_tokens` on this thread.
pub(crate) fn count_field_tokenized() {
    FIELDS_TOKENIZED.with(|n| n.set(n.get() + 1));
}

/// Counts one conversion of a value by OpenCC (`analysis::cjk`).
#[cfg_attr(not(feature = "chinese-convert"), allow(dead_code))]
pub(crate) fn count_conversion() {
    CONVERSIONS.with(|n| n.set(n.get() + 1));
}

/// The values this thread converted under `convert=` since the last call, which resets it.
pub fn take_conversions() -> u64 {
    CONVERSIONS.with(|n| n.replace(0))
}

/// The field values this thread tokenized for their positions (`try_field_tokens`: the row
/// analyzer's `analyze_row`, `check_row` and the like) since the last call, which resets it.
pub fn take_fields_tokenized() -> u64 {
    FIELDS_TOKENIZED.with(|n| n.replace(0))
}

/// The limit on a row's distinct term bytes this thread's test set (`None`: 2^32 - 1).
pub(crate) fn term_bytes_limit() -> Option<u64> {
    TERM_BYTES.with(Cell::get)
}

/// Lowers the limit on a row's distinct term bytes (over all its fields, each distinct term once)
/// to `n` for this thread, for the analyzed-row writer and reader and both builder paths; 0
/// restores 2^32 - 1, and `n` is capped there.
pub fn set_term_bytes_limit(n: u64) {
    TERM_BYTES.with(|l| l.set((n != 0).then_some(n.min(u64::from(u32::MAX)))));
}

/// The position and span limits this thread's test set (`None`: the default, 2^32 - 1).
pub(crate) fn limits() -> (Option<u64>, Option<u64>) {
    let (p, s, _) = LIMITS.with(Cell::get);
    (p, s)
}

/// The term limit this thread's test set, capping every analyzer's `max_term_bytes` for the
/// analyzed-row writer and decoder.
pub(crate) fn term_limit() -> Option<usize> {
    LIMITS.with(Cell::get).2
}

/// Lowers the builder's position limit and its span limit to `n` for this thread (C16, I21,
/// ruling P4): a position is placed iff below `n`, a row's span total accepted iff at most `n`.
/// 0 restores both defaults (2^32 - 1); `n` is capped there.
pub fn set_position_limit(n: u64) {
    let n = (n != 0).then_some(n.min(u64::from(u32::MAX)));
    LIMITS.with(|l| l.set((n, n, l.get().2)));
}

/// Lowers the builder's whole-row span limit alone to `n` for this thread; 0 restores 2^32 - 1.
pub fn set_span_limit(n: u64) {
    let n = (n != 0).then_some(n.min(u64::from(u32::MAX)));
    LIMITS.with(|l| l.set((l.get().0, n, l.get().2)));
}

/// Caps every analyzer's longest term (`Analyzer::max_term_bytes`) at `n` bytes for this thread's
/// analyzed-row writer and decoder: a hand-set term limit for tests. 0 removes the cap.
#[doc(hidden)]
pub fn set_term_limit(n: usize) {
    LIMITS.with(|l| l.set((l.get().0, l.get().1, (n != 0).then_some(n))));
}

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
    let want: Vec<(u64, f64, f64)> = want.iter().map(|&(id, s)| (id, s, s.abs())).collect();
    check_ranking_mass(got, &want, k)
}

/// The engine computes each term's contribution in f32 (the weight folded into the idf, a few
/// roundings each), so a score is exact to about this much of the sum of its contributions'
/// magnitudes: what bounds the error when contributions cancel.
pub const GAMMA: f64 = 1e-6;

/// `check_ranking` against `search_mass`'s answer: each score within the tolerance, or within
/// `GAMMA` times the sum of its contributions' magnitudes (where large ones cancel).
pub fn check_ranking_mass(got: &[(u64, f32)], want: &[(u64, f64, f64)], k: usize) -> Result<(), String> {
    let tol = |s: f64, mass: f64| (1e-5 * s.abs().max(1.0)).max(GAMMA * mass);
    if got.len() != want.len().min(k) {
        return Err(format!("{} hits, want {}", got.len(), want.len().min(k)));
    }
    let by_id: HashMap<u64, (f64, f64)> = want.iter().map(|&(id, s, m)| (id, (s, m))).collect();
    let Some((kth, kmass)) = want.get(got.len().wrapping_sub(1)).map(|w| (w.1, w.2)) else { return Ok(()) };
    for (i, &(id, s)) in got.iter().enumerate() {
        let Some(&(w, mass)) = by_id.get(&id) else { return Err(format!("hit {i}: id {id} doesn't match")) };
        if (s as f64 - w).abs() > tol(w, mass) {
            return Err(format!("hit {i}: id {id} scores {s}, want {w}"));
        }
        if w < kth - tol(kth, kmass) {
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
    let positive = q.positive_weighted(); // each term once, its occurrences' weights summed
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
            .map(|&(t, w)| {
                let tf = d.iter().filter(|x| **x == t).count() as f64;
                let idf = (1.0 + (n - df(t) + 0.5) / (df(t) + 0.5)).ln();
                w * idf * tf * (p.k1 + 1.0) / (tf + p.k1 * (1.0 - p.b + p.b * d.len() as f64 / avgdl))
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

use crate::value::pg_cmp;
use crate::{Agg, AggOutput, CmpOp, Decimal, Filter, Pred, RangeOp, Schema, SortKey, Span, TextValue, Value, Weighting};

/// One row for the reference: its id, each text field's value (array elements; one element for
/// a plain string; `None` is NULL), each covered column's value, and whether it is excluded.
#[derive(Clone, Debug)]
pub struct Row {
    pub id: u64,
    pub texts: Vec<Option<Vec<String>>>,
    pub values: Vec<Value<'static>>,
    pub excluded: bool,
}

/// `v`'s bytes, for comparing values in tests (NaN equal to NaN).
pub fn encode_value(v: &Value, out: &mut Vec<u8>) {
    v.encode(out)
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
                crate::analyzer::try_field_tokens(&spec.analyzer, spec.gaps, TextValue::Many(&els), |t, p| out.push((t.to_string(), p))).expect("rows within the position limit");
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
/// Patterns never add to a term's weight (foundation revision 5): a matched term the query names
/// plainly, or an earlier scoring pattern matched, is there with weight 0.
fn expand_in(q: &Query, vocab: &[String]) -> Query {
    /// The walk's context: whether what it reaches scores, the query's plain scoring terms, the
    /// terms a scoring pattern already matched.
    struct Cx<'a> {
        vocab: &'a [String],
        plain: Vec<&'a str>,
        seen: Vec<String>,
    }
    fn walk(q: &Query, cx: &mut Cx, scoring: bool) -> Query {
        match q {
            Query::Term(_) | Query::Phrase(_) => q.clone(),
            Query::And(qs) => Query::And(qs.iter().map(|q| walk(q, cx, scoring)).collect()),
            Query::Or(qs) => Query::Or(qs.iter().map(|q| walk(q, cx, scoring)).collect()),
            Query::AtLeast { min, kids } => Query::AtLeast { min: *min, kids: kids.iter().map(|q| walk(q, cx, scoring)).collect() },
            Query::Not(q) => Query::Not(Box::new(walk(q, cx, false))),
            Query::Boost(q, w) => Query::Boost(Box::new(walk(q, cx, scoring)), *w),
            Query::All => Query::All,
            Query::AnyTerm => Query::AnyTerm,
            // unscored expansions weigh nothing anyway
            Query::Unscored { inner, src } => Query::Unscored { inner: Box::new(walk(inner, cx, false)), src: src.clone() },
            Query::Span(s) => Query::Span(Box::new(span(s, cx, scoring))),
            pattern => {
                let mut p = pattern.pattern().expect("a checked query").expect("a pattern node");
                let mut terms = Vec::new();
                for t in cx.vocab.iter().filter(|t| p.matches(t.as_bytes())) {
                    let weighs = !scoring || (!cx.plain.contains(&t.as_str()) && !cx.seen.contains(t));
                    if weighs && scoring {
                        cx.seen.push(t.clone());
                    }
                    terms.push(if weighs { Query::Term(t.clone()) } else { Query::Boost(Box::new(Query::Term(t.clone())), 0.0) });
                }
                Query::Or(terms)
            }
        }
    }
    /// `s` with each slot's patterns expanded (a negated relation's excluded side scores nothing).
    fn span(s: &Span, cx: &mut Cx, scoring: bool) -> Span {
        let b = |s: &Span, cx: &mut Cx, scoring: bool| Box::new(span(s, cx, scoring));
        match s {
            Span::Slot(q) => Span::Slot(walk(q, cx, scoring)),
            Span::AllAt(qs) => Span::AllAt(qs.iter().map(|q| walk(q, cx, scoring)).collect()),
            Span::Whole => Span::Whole,
            Span::Empty => Span::Empty,
            Span::Or(ks) => Span::Or(ks.iter().map(|k| span(k, cx, scoring)).collect()),
            Span::Ordered(ks) => Span::Ordered(ks.iter().map(|k| span(k, cx, scoring)).collect()),
            Span::Unordered(ks) => {
                let mut kids: Vec<Span> = ks.iter().map(|k| span(k, cx, scoring)).collect();
                crate::span::keep_groups(ks, &mut kids).expect("a checked span keeps its groups");
                Span::Unordered(kids)
            }
            Span::Gaps { lo, hi, inner } => Span::Gaps { lo: *lo, hi: *hi, inner: b(inner, cx, scoring) },
            Span::MaxWidth(w, k) => Span::MaxWidth(*w, b(k, cx, scoring)),
            Span::Window(f, k) => Span::Window(*f, b(k, cx, scoring)),
            Span::Containing(x, y) => Span::Containing(b(x, cx, scoring), b(y, cx, scoring)),
            Span::ContainedBy(x, y) => Span::ContainedBy(b(x, cx, scoring), b(y, cx, scoring)),
            Span::NotContaining(x, y) => Span::NotContaining(b(x, cx, scoring), b(y, cx, false)),
            Span::NotContainedBy(x, y) => Span::NotContainedBy(b(x, cx, scoring), b(y, cx, false)),
            Span::Overlapping(x, y) => Span::Overlapping(b(x, cx, scoring), b(y, cx, scoring)),
            Span::NonOverlapping(x, y) => Span::NonOverlapping(b(x, cx, scoring), b(y, cx, false)),
            Span::Before(x, y) => Span::Before(b(x, cx, scoring), b(y, cx, scoring)),
            Span::After(x, y) => Span::After(b(x, cx, scoring), b(y, cx, scoring)),
        }
    }
    let mut cx = Cx { vocab, plain: q.positive_terms(), seen: Vec::new() };
    walk(q, &mut cx, true)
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

    /// A leaf's truth for row `i`, and when TRUE its contributions in order: each term the row
    /// holds, `w · idf · tf_part` (terms it lacks add nothing), or its constant.
    fn leaf(&self, i: usize, field: u16, query: &Query, weight: Weighting) -> (Tv, Vec<f64>) {
        let Some(fr) = self.fields.get(field as usize) else { return (Tv::U, vec![]) };
        let Some(terms) = &fr.rows[i] else { return (Tv::U, vec![]) };
        // truth from the row's text, as a host's recheck would see it
        let spec = &self.s.fields[field as usize];
        let els: Vec<&str> = self.rows[i].texts[field as usize].as_ref().expect("not NULL").iter().map(String::as_str).collect();
        if !query.matcher().expect("a checked query").matches_value(&spec.analyzer, spec.gaps, TextValue::Many(&els)).expect("rows within the position limit") {
            return (Tv::F, vec![]);
        }
        let q = expand_in(query, &fr.vocab);
        let parts = match weight {
            Weighting::Constant(c) => vec![c as f64],
            _ => {
                let p = self.s.fields[field as usize].params;
                let dl = terms.len() as f64;
                q.positive_weighted()
                    .into_iter()
                    .filter_map(|(t, w)| {
                        let tf = terms.iter().filter(|x| x.0 == t).count() as f64;
                        let df = fr.df.get(t).copied().unwrap_or(0.0);
                        let idf = (1.0 + (fr.n - df + 0.5) / (df + 0.5)).ln();
                        (tf > 0.0).then(|| w * idf * tf * (p.k1 + 1.0) / (tf + p.k1 * (1.0 - p.b + p.b * dl / fr.avglen)))
                    })
                    .collect()
            }
        };
        (Tv::T, parts)
    }

    fn truth(&self, i: usize, p: &Pred) -> Tv {
        match p {
            Pred::Leaf { field, query, weight } => self.leaf(i, *field, query, *weight).0,
            Pred::Filter(f) => match crate::value::filter_truth(f, &self.rows[i].values) {
                Some(b) => Tv::of(b),
                None => Tv::U,
            },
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
    /// `acc` is (the score, the sum of its contributions' magnitudes).
    fn score(&self, i: usize, p: &Pred, acc: &mut (f64, f64)) {
        match p {
            Pred::Leaf { field, query, weight } => {
                // each contribution into the one accumulator, as the engine adds them
                if let (Tv::T, parts) = self.leaf(i, *field, query, *weight) {
                    parts.into_iter().for_each(|x| *acc = (acc.0 + x, acc.1 + x.abs()));
                }
            }
            Pred::And(ps) | Pred::Or(ps) => ps.iter().for_each(|p| self.score(i, p, acc)),
            Pred::Not(p) => self.score(i, p, acc),
            Pred::DisMax(ps) => {
                let best = ps
                    .iter()
                    .filter(|p| self.holds_leaf(i, p))
                    .map(|p| {
                        let mut a = (0.0, 0.0);
                        self.score(i, p, &mut a);
                        a
                    })
                    .reduce(|x, y| if y.0 > x.0 { y } else { x });
                if let Some(b) = best {
                    *acc = (acc.0 + b.0, acc.1 + b.1);
                }
            }
            Pred::Filter(_) | Pred::True => {}
        }
    }

    /// The unexcluded rows where `pred` is TRUE, with their scores, in row order.
    fn matches(&self, pred: &Pred) -> Vec<(usize, f64, f64)> {
        (0..self.rows.len())
            .filter(|&i| !self.rows[i].excluded && self.truth(i, pred) == Tv::T)
            .map(|i| {
                let mut acc = (0.0, 0.0);
                self.score(i, pred, &mut acc);
                (i, acc.0, acc.1)
            })
            .collect()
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
    search_mass(rows, s, pred, order).into_iter().map(|(id, sc, _)| (id, sc)).collect()
}

/// `search`, each hit with the sum of its contributions' magnitudes too (see `check_ranking_mass`).
pub fn search_mass(rows: &[Row], s: &Schema, pred: &Pred, order: &[SortKey]) -> Vec<(u64, f64, f64)> {
    let e = Eval::new(rows, s);
    let mut hits = e.matches(pred);
    let order = if order.is_empty() { &[SortKey::Score][..] } else { order };
    hits.sort_by(|&(i, x, _), &(j, y, _)| {
        order.iter().map(|k| key_cmp(k, (&rows[i], x), (&rows[j], y))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal).then(rows[i].id.cmp(&rows[j].id))
    });
    hits.into_iter().map(|(i, sc, mass)| (rows[i].id, sc, mass)).collect()
}

/// The aggregates of the unexcluded rows where `pred` is TRUE, grouped by the `group_by` columns
/// (none or one), groups sorted by key (NULL last); see `agg::reference`.
pub fn aggregate(rows: &[Row], s: &Schema, pred: &Pred, aggs: &[Agg], group_by: &[u16]) -> AggOutput {
    let e = Eval::new(rows, s);
    let mut hits: Vec<&Row> = e.matches(pred).into_iter().map(|(i, _, _)| &rows[i]).collect();
    hits.sort_by_key(|r| r.id);
    crate::agg::reference(&hits, s, aggs, group_by)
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
            // wide values (more digits than an i128 holds at the scale), mixed with the narrow ones
            // in blocks, summaries, filters, sorts and sums; texts not exact at the scale are left out
            let big = "170141183460469231731687303715884105728"; // 2^127
            let wide = [format!("1{}", "0".repeat(40)), format!("-1{}", "0".repeat(40)), big.to_string(), format!("-{big}9"), "123456789".repeat(6), format!("-{}", "987654321".repeat(5)), format!("3{}.5", "0".repeat(45))];
            v.extend(wide.iter().filter_map(|t| Value::numeric_from_text(t, Some(s))));
            v
        }
        K::NumericAny => [dec(-15, 1), dec(10, 1), dec(100, 2), dec(15, 1), dec(2, 0), dec(10i128.pow(38) - 1, 38)].into_iter().chain([Decimal::NaN, Decimal::PosInf, Decimal::NegInf].map(Value::Numeric)).collect(),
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
            let words = |next: &mut dyn FnMut() -> u64| {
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
        let word = |next: &mut dyn FnMut() -> u64| vocab[(((next() % 1000) as f64 / 1000.0).powi(2) * vocab.len() as f64) as usize].clone();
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
            let query = match next() % 10 {
                0 | 1 => Query::Boost(Box::new(query), [0.5, 2.0, -1.0, 0.0, 1e30][(next() % 5) as usize]),
                2 if weight != Weighting::Bm25 => Query::All,
                _ => query,
            };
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

// ---- The write path's merge fixtures (Task 9): counters, holds, mutants and site attribution.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Term entries a merge's walks advance past after reading them (W0's `merge_needs` and
/// `merged`, and a prepared merge's sizing pass and assembly): Task 0's "consumed".
pub static TERM_WALKS: AtomicU64 = AtomicU64::new(0);
/// Comparisons of two inputs' next output keys in a prepared merge's walks (its sizing pass and assembly).
pub static KEY_COMPARES: AtomicU64 = AtomicU64::new(0);
/// The bytes those comparisons read of the keys themselves, beyond the integers the walk keeps.
pub static KEY_BYTES: AtomicU64 = AtomicU64::new(0);
/// Work a prepared merge reported to its stop's intervals (R7): postings, positions, bytes,
/// column rows and summaries. Between two stop calls it grows by at most the interval.
pub static WORK: AtomicU64 = AtomicU64::new(0);
/// A prepared merge's operations counted where they run, apart from any ticker (F11): rows
/// counted, gathered, mapped and copied, postings and positions decoded, copied and encoded,
/// section bytes checksummed and copied. `largest_gap` in the tests reads it between stop calls.
pub static OPS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn op(n: usize) {
    OPS.fetch_add(n as u64, Relaxed);
}

/// The rows a prepared merge's column sizing walked (`merge_column_bound`), counted where they
/// are walked, apart from any ticker (G7).
pub static COLUMN_ROWS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn column_row() {
    COLUMN_ROWS.fetch_add(1, Relaxed);
}

/// The most bytes of batch bounds a prepared merge's queue held at once (R14 item 2).
pub static QUEUED_PEAK: AtomicU64 = AtomicU64::new(0);
/// A prepared merge's workers alive now.
pub static WORKERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn term_walked() {
    TERM_WALKS.fetch_add(1, Relaxed);
}

pub(crate) fn key_compared() {
    KEY_COMPARES.fetch_add(1, Relaxed);
}

/// `n` bytes of two keys compared: operations too (F11).
pub(crate) fn key_bytes(n: usize) {
    KEY_BYTES.fetch_add(n as u64, Relaxed);
    op(n);
}

pub(crate) fn work(n: u64) {
    WORK.fetch_add(n, Relaxed);
}

pub(crate) fn queued(q: u64) {
    QUEUED_PEAK.fetch_max(q, Relaxed);
}

/// Workers waiting on the byte quota now (inside `acquire`'s wait).
pub static QUOTA_WAITING: AtomicUsize = AtomicUsize::new(0);
/// The bytes of batch bounds a prepared merge's queue still held reserved when it ended (F10:
/// 0 once every reservation is released through its owner).
pub static QUEUE_LEFT: AtomicU64 = AtomicU64::new(0);
/// The worker whose start fails (`usize::MAX`: none), and the batch whose append panics.
static FAIL_SPAWN: AtomicUsize = AtomicUsize::new(usize::MAX);
static PANIC_APPEND: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Worker `k`'s start fails from now (None: none), once a worker waits on the quota (F10).
pub fn fail_spawn(k: Option<usize>) {
    FAIL_SPAWN.store(k.unwrap_or(usize::MAX), Relaxed);
}

/// The append of batch `b` panics from now (None: none), once a worker waits on the quota.
pub fn panic_in_append(b: Option<usize>) {
    PANIC_APPEND.store(b.unwrap_or(usize::MAX), Relaxed);
}

/// Waits (at most 10 s) until a worker waits on the quota, so the failure finds one waiting.
fn until_waiting() {
    let t = std::time::Instant::now();
    while QUOTA_WAITING.load(Relaxed) == 0 && t.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub(crate) fn spawn_fails(k: usize) -> bool {
    let hit = FAIL_SPAWN.load(Relaxed) == k;
    if hit {
        until_waiting();
    }
    hit
}

pub(crate) fn append_panics(b: usize) {
    if PANIC_APPEND.load(Relaxed) == b {
        until_waiting();
        panic!("injected panic in the append of batch {b}");
    }
}

thread_local! {
    /// The token a highlight places that panics, counted down on this thread (0: none).
    static PANIC_PLACING: Cell<u64> = const { Cell::new(0) };
}

/// From now on, on this thread, the `n`th token a highlight places panics (None: none): a panic
/// inside placement, which reaches the caller as it came (fixes-fr4 I1).
pub fn panic_in_placement(n: Option<u64>) {
    PANIC_PLACING.with(|p| p.set(n.unwrap_or(0)));
}

pub(crate) fn placing() {
    PANIC_PLACING.with(|p| match p.get() {
        0 => {}
        1 => {
            p.set(0);
            panic!("injected panic in a highlight's placement");
        }
        n => p.set(n - 1),
    });
}

/// Counts a worker while it lives.
pub(crate) struct WorkerCount;

impl WorkerCount {
    pub(crate) fn enter() -> WorkerCount {
        WORKERS.fetch_add(1, Relaxed);
        WorkerCount
    }
}

impl Drop for WorkerCount {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Relaxed);
    }
}

/// A cancellable latch for the slow-batch and busy-worker fixtures (I40): workers arrive and
/// wait until the test opens it or the merge stops; the test can wait for arrivals. Not a
/// `Barrier`, which no stop can release.
pub struct Latch {
    state: std::sync::Mutex<(usize, bool)>,
    cv: std::sync::Condvar,
}

impl Default for Latch {
    fn default() -> Self {
        Self::new()
    }
}

impl Latch {
    pub const fn new() -> Latch {
        Latch { state: std::sync::Mutex::new((0, false)), cv: std::sync::Condvar::new() }
    }

    /// Closed again, nobody arrived.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = (0, false);
    }

    /// Waits until `n` workers have arrived, at most `timeout`; whether they did.
    pub fn wait_arrived(&self, n: usize, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut s = self.state.lock().unwrap();
        while s.0 < n {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            s = self.cv.wait_timeout(s, deadline - now).unwrap().0;
        }
        true
    }

    /// Releases every worker waiting, and every one to come.
    pub fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }

    /// A worker's wait: true once open, false once `stop` is set (the merge stopped).
    fn hold(&self, stop: &AtomicBool) -> bool {
        let mut s = self.state.lock().unwrap();
        s.0 += 1;
        self.cv.notify_all();
        loop {
            if s.1 {
                return true;
            }
            if stop.load(Relaxed) {
                return false;
            }
            s = self.cv.wait_timeout(s, std::time::Duration::from_millis(1)).unwrap().0;
        }
    }

    fn wake(&self) {
        self.cv.notify_all();
    }
}

static HOLDS: std::sync::Mutex<Vec<(usize, &'static Latch)>> = std::sync::Mutex::new(Vec::new());

/// Holds the worker that takes batch `batch` at `until`, before it takes its quota (I40).
pub fn hold_batch(batch: usize, until: &'static Latch) {
    HOLDS.lock().unwrap().push((batch, until));
}

/// No batch held.
pub fn clear_holds() {
    HOLDS.lock().unwrap().clear();
}

/// A worker about to take its quota for batch `b`: false if the merge stopped while it was held.
pub(crate) fn hold_point(b: usize, stop: &AtomicBool) -> bool {
    let latch = HOLDS.lock().unwrap().iter().find(|h| h.0 == b).map(|h| h.1);
    latch.is_none_or(|l| l.hold(stop))
}

/// Wakes every held worker so that it sees the merge's stop.
pub(crate) fn wake_holds() {
    for (_, l) in HOLDS.lock().unwrap().iter() {
        l.wake();
    }
}

static QUOTA_MUTANT: AtomicBool = AtomicBool::new(false);

/// `queue_quota_atomic`'s RED mutant: the quota tested and reserved under two holds of its mutex.
pub fn set_quota_mutant(on: bool) {
    QUOTA_MUTANT.store(on, Relaxed);
}

pub(crate) fn quota_mutant() -> bool {
    QUOTA_MUTANT.load(Relaxed)
}

thread_local! {
    /// The site this thread's allocations are charged to (`Site`; 0: none, `IGNORED`: the
    /// oracle's own bookkeeping).
    static SITE: Cell<u8> = const { Cell::new(0) };
    /// The batch a merge sized on this thread reserves a word short (`batch_bound_refused`).
    static OVERRUN: Cell<Option<usize>> = const { Cell::new(None) };
    /// This thread's last assembly's batches: first output key, encoded bytes, bound.
    static BATCHES: std::cell::RefCell<Vec<(Vec<u8>, u64, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The site of the oracle's own bookkeeping, which a test's allocator leaves uncounted.
pub const IGNORED: u8 = 255;

/// The most the system's allocator takes for a block of `n` bytes, by the rule that a builder's memory is
/// counted by.
pub fn taken(n: usize) -> usize {
    crate::chunked::taken(n)
}

/// Charges this thread's allocations to `site` while it lives (C22's per-site attribution).
pub struct Site(u8);

impl Site {
    pub fn enter(site: u8) -> Site {
        Site(SITE.with(|s| s.replace(site)))
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = SITE.try_with(|s| s.set(self.0));
    }
}

/// The site this thread's allocations are charged to now: for a test's counting allocator
/// (never allocates).
pub fn current_site() -> u8 {
    SITE.try_with(Cell::get).unwrap_or(0)
}

/// The charges a prepared merge's estimate sums, by site number: (site, name).
pub fn charge_sites() -> Vec<(u8, &'static str)> {
    crate::prepared::Charge::ALL.iter().map(|&c| (c as u8, c.name())).collect()
}

/// The batch a merge sized on this thread from now reserves a word short (None: none).
pub fn set_overrun_batch(batch: Option<usize>) {
    OVERRUN.with(|o| o.set(batch));
}

pub(crate) fn overrun_batch() -> Option<usize> {
    OVERRUN.with(Cell::get)
}

pub(crate) fn record_batch(first: &[u8], bytes: u64, bound: u64) {
    let _s = Site::enter(IGNORED);
    BATCHES.with(|b| b.borrow_mut().push((first.to_vec(), bytes, bound)));
}

/// This thread's last assembly: per batch, its first output key, encoded bytes and bound (C1).
pub fn take_batches() -> Vec<(Vec<u8>, u64, u64)> {
    BATCHES.with(|b| std::mem::take(&mut *b.borrow_mut()))
}

/// R14's witnesses: `estimate()` by class (E1–E12), summing to it.
pub fn estimate_terms(p: &crate::PreparedMerge) -> Vec<(&'static str, u64)> {
    p.estimate_terms()
}

/// `estimate_terms` with each charge's site number: the production charges themselves (a
/// negative control's dropped charge is 0 in both).
pub fn estimate_charges(p: &crate::PreparedMerge) -> Vec<(u8, &'static str, u64)> {
    p.charges().unwrap_or_default().into_iter().map(|(c, b)| (c as u8, c.name(), b)).collect()
}

/// `Merge::estimate_floor` by class, as `estimate_charges` lists the estimate's.
pub fn floor_charges(m: &crate::Merge) -> Vec<(u8, &'static str, u64)> {
    m.floor_charges().unwrap_or_default().into_iter().map(|(c, b)| (c as u8, c.name(), b)).collect()
}

/// A column's four section tags (`PLAIN_TAG`, `DICT_TAG`, ...) and whether it keeps a
/// dictionary; None for no such column.
pub fn column_encoding(seg: &crate::Segment, column: u16) -> Option<([u16; 4], bool)> {
    seg.index().columns.get(column as usize).map(|c| (c.tags(), c.is_dict()))
}

/// Where row id `id` is stored in the bytes `seg` was opened from, and its width (pg's
/// `test_replace_cache_file`).
pub fn stored_id_at(seg: &crate::Segment, id: u64) -> Option<(u64, usize)> {
    seg.index().stored_id_at(id)
}

pub const PLAIN_TAG: u16 = crate::column::PLAIN;
pub const DICT_TAG: u16 = crate::column::DICT;

/// The prepared merge's cut table, as output keys (`mixed_schema_cuts`).
pub fn prepared_cuts(p: &crate::PreparedMerge) -> Vec<Vec<u8>> {
    p.cuts().to_vec()
}

// ---- An analyzed row's expansion (C4, I11, I20, I34).

/// Terms, expanded term bytes and positions the analyzed decoder has read, in every pass: what
/// a test's stop reads to find the gaps between its calls.
pub static EXPANDED_TERMS: AtomicU64 = AtomicU64::new(0);
pub static EXPANDED_BYTES: AtomicU64 = AtomicU64::new(0);
pub static EXPANDED_POSITIONS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn expanded(terms: u64, bytes: u64, positions: u64) {
    EXPANDED_TERMS.fetch_add(terms, Relaxed);
    EXPANDED_BYTES.fetch_add(bytes, Relaxed);
    EXPANDED_POSITIONS.fetch_add(positions, Relaxed);
}

thread_local! {
    /// The new keys' bytes the builder's last pass 1 summed (`add_analyzed`).
    static NEW_KEY_BYTES: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn set_new_key_bytes(n: u64) {
    NEW_KEY_BYTES.with(|c| c.set(n));
}

/// The new keys' bytes the builder's last pass 1 on this thread summed: what pass 2 holds.
pub fn new_key_bytes() -> u64 {
    NEW_KEY_BYTES.with(Cell::get)
}

/// The decoder's passes, as `fail_reservation` names them.
#[cfg(feature = "fail_reservation")]
pub(crate) const PASS_CHECK: u8 = 1;
#[cfg(feature = "fail_reservation")]
pub(crate) const PASS1: u8 = 2;
#[cfg(feature = "fail_reservation")]
pub(crate) const PASS2: u8 = 3;
/// A highlight (`Highlighter::highlights`, `merge_touching`, `render_tags`, `fragments`).
#[cfg(feature = "fail_reservation")]
pub(crate) const PASS_HIGHLIGHT: u8 = 4;

#[cfg(feature = "fail_reservation")]
const PASSES: [&str; 4] = ["check", "pass1", "pass2", "highlight"];
#[cfg(feature = "fail_reservation")]
const SITES: [&str; 13] = ["term", "positions", "key", "map", "posting", "lexicon_key", "placed", "terms", "rows", "marks", "slots", "tokens", "render"];

#[cfg(feature = "fail_reservation")]
thread_local! {
    /// The decoder pass running on this thread (0: none).
    static PASS: Cell<u8> = const { Cell::new(0) };
    /// The reservation that fails: (pass, site, ordinal).
    static FAIL: Cell<Option<(u8, u8, u64)>> = const { Cell::new(None) };
    /// Each pass's reservations by site, in its last run.
    static COUNTS: Cell<[[u64; SITES.len()]; PASSES.len()]> = const { Cell::new([[0; SITES.len()]; PASSES.len()]) };
    /// The running pass's polls of its stop, counted from 1 (reset as a pass starts).
    static POLLS: Cell<u64> = const { Cell::new(0) };
}

/// A decoder pass while it lives: its reservation counts start again at zero.
#[cfg(feature = "fail_reservation")]
pub(crate) struct Pass(u8);

#[cfg(feature = "fail_reservation")]
impl Pass {
    pub(crate) fn enter(pass: u8) -> Pass {
        COUNTS.with(|c| {
            let mut v = c.get();
            v[pass as usize - 1] = [0; SITES.len()];
            c.set(v);
        });
        POLLS.with(|n| n.set(0));
        Pass(PASS.with(|p| p.replace(pass)))
    }
}

#[cfg(feature = "fail_reservation")]
impl Drop for Pass {
    fn drop(&mut self) {
        PASS.with(|p| p.set(self.0));
    }
}

/// From now on, on this thread, the `ordinal`th reservation at `site` in decoder pass `pass`
/// fails with `OutOfMemory` whatever its size (`check`, `pass1` or `pass2`; `term`, `positions`,
/// `key`, `map`, `posting` or `lexicon_key`). None: none fails. Err names a pass or site unknown.
#[cfg(feature = "fail_reservation")]
pub fn fail_reservation(at: Option<(&str, &str, u64)>) -> Result<(), String> {
    let v = match at {
        None => None,
        Some((pass, site, ordinal)) => {
            let p = PASSES.iter().position(|&n| n == pass).ok_or_else(|| format!("pass {pass:?} is not one of {PASSES:?}"))?;
            let s = SITES.iter().position(|&n| n == site).ok_or_else(|| format!("site {site:?} is not one of {SITES:?}"))?;
            if ordinal == 0 {
                return Err("the ordinal counts from 1".into());
            }
            Some((p as u8 + 1, s as u8, ordinal))
        }
    };
    FAIL.with(|f| f.set(v));
    Ok(())
}

/// A decoder poll of its stop, in the running pass; returns the count so far (the first is 1).
#[cfg(feature = "fail_reservation")]
pub(crate) fn expansion_polled() -> u64 {
    POLLS.with(|n| {
        n.set(n.get() + 1);
        n.get()
    })
}

/// The running decoder pass's polls of its stop so far (a host's stop, called right after the
/// count, sees its own poll counted: the first poll is 1).
#[cfg(feature = "fail_reservation")]
pub fn expansion_polls() -> u64 {
    POLLS.with(Cell::get)
}

/// The decoder pass running on this thread: `check`, `pass1` or `pass2`.
#[cfg(feature = "fail_reservation")]
pub fn expansion_pass() -> Option<&'static str> {
    PASS.with(|p| match p.get() {
        0 => None,
        n => Some(PASSES[n as usize - 1]),
    })
}

/// Each (pass, site) pair's reservations in that pass's last run on this thread.
#[cfg(feature = "fail_reservation")]
pub fn reservation_counts() -> Vec<(&'static str, &'static str, u64)> {
    let c = COUNTS.with(Cell::get);
    let mut out = Vec::new();
    for (p, row) in c.iter().enumerate() {
        for (s, &n) in row.iter().enumerate() {
            if n > 0 {
                out.push((PASSES[p], SITES[s], n));
            }
        }
    }
    out
}

#[cfg(feature = "fail_reservation")]
pub(crate) fn reservation_fails(site: u8) -> bool {
    let pass = PASS.with(Cell::get);
    if pass == 0 {
        return false;
    }
    let n = COUNTS.with(|c| {
        let mut v = c.get();
        v[pass as usize - 1][site as usize] += 1;
        c.set(v);
        v[pass as usize - 1][site as usize]
    });
    FAIL.with(Cell::get) == Some((pass, site, n))
}

/// Whether a prepared merge's allocation-free input size is W0's (`Index::size_bytes`), which
/// cuts its batches.
pub fn section_bytes_match(seg: &crate::Segment) -> bool {
    let _s = Site::enter(IGNORED);
    seg.index().section_bytes() == seg.index().size_bytes()
}

/// What the last `BuildMerge` charged to its budget at its height, and how many merges it made
/// before the one that wrote its output.
pub static BUILD_MERGE_HELD: AtomicUsize = AtomicUsize::new(0);
pub static BUILD_MERGE_PASSES: AtomicUsize = AtomicUsize::new(0);

/// The site of every array a `BuildMerge` allocates.
pub const BUILD_MERGE_SITE: u8 = 200;
