//! Piece 4, part B: a row's score under a scoring policy (spec "Scoring controls", "How it
//! runs"): BM25 with this call's `k1`/`b`, dense and stop-word terms elided, terms added or
//! replaced per field. It walks the search's predicate as 0a's oracle scores (`Eval::score`):
//! every TRUE leaf adds its contributions, `And`, `Or` and `Not` recurse, a dis-max adds only its
//! best child holding a TRUE leaf (scored apart), all into one `f64` rounded once.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::Arc;

use crate::pred::PNode;
use crate::seg::Meta;
use crate::{field_tokens, refuse, FieldSpec, Part, RowAt, Schema, Search, TextValue, Truth, Weighting};

/// Term edits (TIN's `term_add` / `term_replace`), applied once per scored field: each text is
/// analyzed with the field's index analyzer.
#[derive(Clone, Debug, PartialEq)]
pub enum TermEdit {
    /// Terms a leaf on the field already scores keep their weight and are pinned; the others
    /// are added with weight 1 by the field's pseudo-leaf.
    Add(Vec<String>),
    /// The field's leaves score nothing of their own; these terms, weight 1, are its scored set.
    Replace(Vec<String>),
}

/// A relation's scoring policy (TIN's `tin.score` options other than `k1`/`b`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Policy {
    /// A term is dense where `df_f ≥ dense_ratio × N_f`; dense terms score nothing unless pinned
    /// or added. Given, the stop words apply too (`> 1` keeps only them).
    pub dense_ratio: Option<f64>,
    /// The index's `score_stop_words`, stored terms (never analyzed), when `dense_ratio` is given.
    pub stop_words: Vec<String>,
    pub edit: Option<TermEdit>,
}

/// A row's score, explained (`bitbm25.explain_score`).
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreExplain {
    pub value: f32,
    /// The f64 sum before rounding: the contributions of the leaves taken.
    pub sum: f64,
    pub leaves: Vec<LeafExplain>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LeafExplain {
    /// The leaf's number (`Cursor::leaves`' order); None for a term-edit pseudo-leaf.
    pub leaf: Option<usize>,
    pub field: u16,
    /// A constant-scored leaf's constant.
    pub constant: Option<f64>,
    pub truth: Truth,
    /// Under a dis-max: whether every dis-max above it took its branch.
    pub taken: Option<bool>,
    /// A TRUE leaf's scored terms (after the policy), absent ones with `tf` 0.
    pub terms: Vec<TermExplain>,
    /// What the leaf's contributions add up to (counted in the score only when taken).
    pub sum: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TermExplain {
    pub term: String,
    pub weight: f64,
    pub tf: f64,
    pub length: f64,
    pub avglen: f64,
    pub n: f64,
    pub df: f64,
    pub idf: f64,
    pub k1: f64,
    pub b: f64,
    pub contribution: f64,
}

enum Scoring {
    Constant(f64),
    /// (term id, weight) after the policy, in the leaf's term order.
    Terms(Vec<(usize, f64)>),
}

struct Leaf {
    field: u16,
    scoring: Scoring,
}

struct Field {
    spec: FieldSpec,
    n: f64,
    avglen: f64,
    /// This field's scored terms by text.
    ids: HashMap<String, usize>,
}

/// The policy's scoring of one search's rows: built once per scan, then `score` per row.
pub struct Rescore {
    root: PNode,
    leaves: Vec<Leaf>,
    /// The term-edit pseudo-leaves: per field (ascending), the terms they add.
    pseudo: Vec<(u16, Vec<usize>)>,
    /// Every scored term: its field, text and df.
    terms: Vec<(u16, String, f64)>,
    /// The search's parts, and each scored term's postings in each (`score_at`).
    parts: Arc<[Part]>,
    metas: Vec<Vec<Option<Meta>>>,
    /// The fields a row's text is analyzed for.
    fields: BTreeMap<u16, Field>,
    elided: HashSet<(u16, String)>,
}

/// One row's term frequencies (by term id) and lengths (by field).
struct RowTf {
    tf: Vec<f64>,
    dl: BTreeMap<u16, f64>,
}

/// TIN's domains for the per-call BM25 parameters (0a's `Params::valid` stops at 1000).
pub fn check_params(k1: Option<f64>, b: Option<f64>) -> io::Result<()> {
    if let Some(k1) = k1.filter(|k| !(0.0..=10000.0).contains(k)) {
        return Err(refuse("value-out-of-range", format!("k1 must be between 0 and 10000, not {k1}")));
    }
    if let Some(b) = b.filter(|b| !(0.0..=1.0).contains(b)) {
        return Err(refuse("value-out-of-range", format!("b must be between 0 and 1, not {b}")));
    }
    Ok(())
}

impl Rescore {
    /// The policy over `search` (the scan's, whose leaves `Cursor::leaves` numbers): its leaves'
    /// terms as the search expanded them, the statistics of its parts (`N_f`, `avglen_f`, each
    /// scored and edit term's df), each field's params from `schema`. `pinned` holds each leaf's
    /// `Query::pinned_terms` (pinning holds for the leaf's whole field, as TIN's group-wide set).
    pub fn new(search: &Search, schema: &Schema, policy: &Policy, pinned: &[HashSet<String>]) -> io::Result<Rescore> {
        if let Some(r) = policy.dense_ratio.filter(|r| !(r.is_finite() && *r >= 0.0)) {
            return Err(refuse("value-out-of-range", format!("dense_ratio must be finite and at least 0, not {r}")));
        }
        let plan = search.alt();
        if policy.edit.is_some() && has_dismax(&plan.root) {
            return Err(refuse("score-option-conflict", "term edits can't be combined with a dis-max"));
        }
        let segs = crate::views(&search.parts);
        let spec = |f: u16| schema.fields.get(f as usize).cloned().ok_or_else(|| crate::bad_input(format!("field {f} of a schema of {} text fields", schema.fields.len())));
        // fields with a BM25 leaf: the ones the policy scores
        let scored: Vec<u16> = {
            let mut v: Vec<u16> = plan.leaves.iter().filter(|l| l.weight == Weighting::Bm25).map(|l| l.field).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let stop = |t: &str| policy.dense_ratio.is_some() && policy.stop_words.iter().any(|s| s == t);
        // the edit terms per scored field, analyzed with its index analyzer, stop words skipped
        let mut edits: BTreeMap<u16, Vec<String>> = BTreeMap::new();
        if let Some(TermEdit::Add(texts) | TermEdit::Replace(texts)) = &policy.edit {
            for &f in &scored {
                let sp = spec(f)?;
                let mut out: Vec<String> = Vec::new();
                for text in texts {
                    field_tokens(&sp.analyzer, sp.gaps, TextValue::One(text), |t, _| {
                        if !stop(t) && !out.iter().any(|o| o == t) {
                            out.push(t.to_string());
                        }
                    });
                }
                edits.insert(f, out);
            }
        }
        let replace = matches!(policy.edit, Some(TermEdit::Replace(_)));
        let mut pins: BTreeMap<u16, HashSet<&str>> = BTreeMap::new();
        for (l, p) in plan.leaves.iter().zip(pinned) {
            pins.entry(l.field).or_default().extend(p.iter().map(String::as_str));
        }
        if !replace {
            for (&f, ts) in &edits {
                pins.entry(f).or_default().extend(ts.iter().map(String::as_str));
            }
        }
        let mut r = Rescore { root: plan.root.clone(), leaves: Vec::new(), pseudo: Vec::new(), terms: Vec::new(), parts: search.parts.clone(), metas: Vec::new(), fields: BTreeMap::new(), elided: HashSet::new() };
        for &f in &scored {
            let fs = || segs.iter().filter_map(|(s, _)| s.fields.get(f as usize));
            let n: f64 = fs().map(|x| x.stats.n).sum();
            let total: f64 = fs().map(|x| x.stats.total_len as f64).sum();
            r.fields.insert(f, Field { spec: spec(f)?, n, avglen: (total / n.max(1.0)).max(f64::MIN_POSITIVE), ids: HashMap::new() });
        }
        let df = |f: u16, t: &str| segs.iter().map(|(s, _)| s.lookup_in(f, t.as_bytes()).map_or(0, |m| m.df as u64)).sum::<u64>() as f64;
        let id = |r: &mut Rescore, f: u16, t: &str| -> usize {
            let field = r.fields.get_mut(&f).expect("a scored field");
            if let Some(&j) = field.ids.get(t) {
                return j;
            }
            let metas: Vec<Option<Meta>> = segs.iter().map(|(s, _)| s.lookup_in(f, t.as_bytes())).collect();
            r.terms.push((f, t.to_string(), metas.iter().flatten().map(|m| m.df as u64).sum::<u64>() as f64));
            r.metas.push(metas);
            field.ids.insert(t.to_string(), r.terms.len() - 1);
            r.terms.len() - 1
        };
        for l in &plan.leaves {
            let scoring = match l.weight {
                Weighting::Constant(c) => Scoring::Constant(c as f64),
                _ if replace => Scoring::Terms(Vec::new()),
                _ => {
                    let mut kept = Vec::new();
                    for &(j, w) in &l.positive {
                        let t = plan.terms[j].1.as_str();
                        let fstat = &r.fields[&l.field];
                        let dense = policy.dense_ratio.is_some_and(|ratio| df(l.field, t) >= ratio * fstat.n);
                        if stop(t) || dense && !pins.get(&l.field).is_some_and(|p| p.contains(t)) {
                            r.elided.insert((l.field, t.to_string()));
                            continue;
                        }
                        kept.push((id(&mut r, l.field, t), w));
                    }
                    Scoring::Terms(kept)
                }
            };
            r.leaves.push(Leaf { field: l.field, scoring });
        }
        for (f, ts) in edits {
            // a term a leaf on the field already scores stays in that leaf (term_add)
            let in_leaf = |t: &str| !replace && plan.leaves.iter().any(|l| l.field == f && l.weight == Weighting::Bm25 && l.positive.iter().any(|&(j, _)| plan.terms[j].1 == t));
            let added: Vec<usize> = ts.iter().filter(|t| !in_leaf(t)).map(|t| id(&mut r, f, t)).collect();
            if !added.is_empty() {
                r.pseudo.push((f, added));
            }
        }
        Ok(r)
    }

    /// Whether the policy elides `term` of `field` from every leaf (a stop word, or dense and not
    /// pinned): what `Search::without_scoring` drops when the policy drives the scan.
    pub fn elided(&self, field: u16, term: &str) -> bool {
        self.elided.contains(&(field, term.to_string()))
    }

    /// The scored terms and their weights: each leaf's after the policy, in leaf and term order,
    /// then the pseudo-leaves' (weight 1).
    pub fn weights(&self) -> Vec<(u16, &str, f64)> {
        let mut out = Vec::new();
        for l in &self.leaves {
            if let Scoring::Terms(ts) = &l.scoring {
                out.extend(ts.iter().map(|&(j, w)| (l.field, self.terms[j].1.as_str(), w)));
            }
        }
        for (f, ts) in &self.pseudo {
            out.extend(ts.iter().map(|&j| (*f, self.terms[j].1.as_str(), 1.0)));
        }
        out
    }

    /// One row's score: `truths` its leaves' values (`Cursor::leaves`' order), `text(field)` the
    /// row's value of a field (None: NULL), `k1`/`b` the call's (None: each field's own).
    pub fn score<'t>(&self, truths: &[Truth], text: &dyn Fn(u16) -> Option<TextValue<'t>>, k1: Option<f64>, b: Option<f64>) -> io::Result<f32> {
        check_params(k1, b)?;
        let row = self.row(text);
        let mut acc = 0.0;
        self.node(&self.root, truths, &row, (k1, b), &mut acc, &mut None, None);
        self.pseudo_into(truths, &row, (k1, b), &mut acc, &mut None);
        Ok(acc as f32)
    }

    /// `score` of the row at `at` (`Cursor::row` of a cursor over this rescore's search), its
    /// term frequencies and lengths read from the index instead of its text: the same numbers
    /// (the index holds the row as its analyzer tokenized it), so the same score, bit for bit.
    pub fn score_at(&self, truths: &[Truth], at: RowAt, k1: Option<f64>, b: Option<f64>) -> io::Result<f32> {
        check_params(k1, b)?;
        let row = self.row_at(at);
        let mut acc = 0.0;
        self.node(&self.root, truths, &row, (k1, b), &mut acc, &mut None, None);
        self.pseudo_into(truths, &row, (k1, b), &mut acc, &mut None);
        Ok(acc as f32)
    }

    /// `explain` of the row at `at`, as `score_at` reads it.
    pub fn explain_at(&self, truths: &[Truth], at: RowAt, k1: Option<f64>, b: Option<f64>) -> io::Result<ScoreExplain> {
        check_params(k1, b)?;
        self.explained(truths, &self.row_at(at), (k1, b))
    }

    /// `score`, with every leaf's terms and numbers.
    pub fn explain<'t>(&self, truths: &[Truth], text: &dyn Fn(u16) -> Option<TextValue<'t>>, k1: Option<f64>, b: Option<f64>) -> io::Result<ScoreExplain> {
        check_params(k1, b)?;
        self.explained(truths, &self.row(text), (k1, b))
    }

    fn explained(&self, truths: &[Truth], row: &RowTf, (k1, b): (Option<f64>, Option<f64>)) -> io::Result<ScoreExplain> {
        let (mut acc, mut leaves) = (0.0, Vec::new());
        self.node(&self.root, truths, row, (k1, b), &mut acc, &mut Some(&mut leaves), None);
        self.pseudo_into(truths, row, (k1, b), &mut acc, &mut Some(&mut leaves));
        Ok(ScoreExplain { value: acc as f32, sum: acc, leaves })
    }

    fn row<'t>(&self, text: &dyn Fn(u16) -> Option<TextValue<'t>>) -> RowTf {
        let mut row = RowTf { tf: vec![0.0; self.terms.len()], dl: BTreeMap::new() };
        for (&f, field) in self.fields.iter().filter(|(_, x)| !x.ids.is_empty()) {
            let Some(v) = text(f) else { continue };
            let mut n = 0u64;
            field_tokens(&field.spec.analyzer, field.spec.gaps, v, |t, _| {
                n += 1;
                if let Some(&j) = field.ids.get(t) {
                    row.tf[j] += 1.0;
                }
            });
            row.dl.insert(f, n as f64);
        }
        row
    }

    /// `row` from the index: each scored term's tf from its postings in the row's part, each
    /// field's length as the part stores it (a NULL field: none, as a NULL value's text).
    fn row_at(&self, at: RowAt) -> RowTf {
        let (part, r) = (at.part as usize, at.row as usize);
        let idx = self.parts[part].segment.index();
        let mut row = RowTf { tf: vec![0.0; self.terms.len()], dl: BTreeMap::new() };
        for (&f, field) in self.fields.iter().filter(|(_, x)| !x.ids.is_empty()) {
            let Some(fd) = idx.fields.get(f as usize).filter(|fd| !fd.is_null(r)) else { continue };
            row.dl.insert(f, fd.dl(r) as f64);
            for &j in field.ids.values() {
                if let Some(m) = &self.metas[j][part] {
                    row.tf[j] = idx.postings(m).tf_at(r) as f64;
                }
            }
        }
        row
    }

    /// Term `j`'s contribution at weight `w` (the oracle's formula and order), None when the row
    /// lacks it; with its numbers when `explain`.
    fn term(&self, j: usize, w: f64, row: &RowTf, (k1, b): (Option<f64>, Option<f64>)) -> TermExplain {
        let (f, ref t, df) = self.terms[j];
        let field = &self.fields[&f];
        let (k1, b) = (k1.unwrap_or(field.spec.params.k1), b.unwrap_or(field.spec.params.b));
        let (tf, dl) = (row.tf[j], row.dl.get(&f).copied().unwrap_or(0.0));
        let idf = (1.0 + (field.n - df + 0.5) / (df + 0.5)).ln();
        let contribution = if tf > 0.0 { w * idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * dl / field.avglen)) } else { 0.0 };
        TermExplain { term: t.clone(), weight: w, tf, length: dl, avglen: field.avglen, n: field.n, df, idf, k1, b, contribution }
    }

    /// Adds leaf `i`'s contributions (TRUE only) to `acc`, recording it when explaining.
    fn leaf(&self, i: usize, truths: &[Truth], row: &RowTf, kb: (Option<f64>, Option<f64>), acc: &mut f64, rec: &mut Option<&mut Vec<LeafExplain>>, taken: Option<bool>) {
        let truth = truths.get(i).copied().unwrap_or(Truth::Unknown);
        let l = &self.leaves[i];
        let mut e = LeafExplain { leaf: Some(i), field: l.field, constant: None, truth, taken, terms: Vec::new(), sum: 0.0 };
        match &l.scoring {
            Scoring::Constant(c) => {
                e.constant = Some(*c);
                if truth == Truth::True {
                    *acc += c;
                    e.sum = *c;
                }
            }
            Scoring::Terms(ts) if truth == Truth::True => {
                for &(j, w) in ts {
                    let x = self.term(j, w, row, kb);
                    if x.tf > 0.0 {
                        *acc += x.contribution;
                        e.sum += x.contribution;
                    }
                    if rec.is_some() {
                        e.terms.push(x);
                    }
                }
            }
            Scoring::Terms(_) => {}
        }
        if let Some(rec) = rec {
            rec.push(e);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn node(&self, n: &PNode, truths: &[Truth], row: &RowTf, kb: (Option<f64>, Option<f64>), acc: &mut f64, rec: &mut Option<&mut Vec<LeafExplain>>, taken: Option<bool>) {
        match n {
            PNode::Leaf(i) => self.leaf(*i, truths, row, kb, acc, rec, taken),
            PNode::And(ks) | PNode::Or(ks) => ks.iter().for_each(|k| self.node(k, truths, row, kb, acc, rec, taken)),
            PNode::Not(k) => self.node(k, truths, row, kb, acc, rec, taken),
            PNode::DisMax(ks) => {
                // each child holding a TRUE leaf scored apart; the first best is taken
                let mut best: Option<(usize, f64)> = None;
                let mut kids: Vec<Vec<LeafExplain>> = Vec::new();
                for (c, k) in ks.iter().enumerate() {
                    let mut a = 0.0;
                    let mut mine = Vec::new();
                    let mut sub = rec.as_ref().map(|_| &mut mine);
                    self.node(k, truths, row, kb, &mut a, &mut sub, taken);
                    kids.push(mine);
                    if holds(k, truths) && best.is_none_or(|(_, x)| a > x) {
                        best = Some((c, a));
                    }
                }
                if let Some((_, a)) = best {
                    *acc += a;
                }
                if let Some(rec) = rec {
                    for (c, mut mine) in kids.into_iter().enumerate() {
                        let took = best.is_some_and(|(b, _)| b == c);
                        mine.iter_mut().for_each(|e| e.taken = Some(took && e.taken.unwrap_or(true)));
                        rec.extend(mine);
                    }
                }
            }
            PNode::Filter(_) | PNode::True => {}
        }
    }

    /// The pseudo-leaves, at the root of the sum: TRUE where a leaf on their field is.
    fn pseudo_into(&self, truths: &[Truth], row: &RowTf, kb: (Option<f64>, Option<f64>), acc: &mut f64, rec: &mut Option<&mut Vec<LeafExplain>>) {
        for (f, ts) in &self.pseudo {
            let on = self.leaves.iter().enumerate().any(|(i, l)| l.field == *f && truths.get(i) == Some(&Truth::True));
            let mut e = LeafExplain { leaf: None, field: *f, constant: None, truth: if on { Truth::True } else { Truth::False }, taken: None, terms: Vec::new(), sum: 0.0 };
            if on {
                for &j in ts {
                    let x = self.term(j, 1.0, row, kb);
                    if x.tf > 0.0 {
                        *acc += x.contribution;
                        e.sum += x.contribution;
                    }
                    if rec.is_some() {
                        e.terms.push(x);
                    }
                }
            }
            if let Some(rec) = rec {
                rec.push(e);
            }
        }
    }
}

/// Whether a leaf under `n` is TRUE.
fn holds(n: &PNode, truths: &[Truth]) -> bool {
    match n {
        PNode::Leaf(i) => truths.get(*i) == Some(&Truth::True),
        PNode::And(ks) | PNode::Or(ks) | PNode::DisMax(ks) => ks.iter().any(|k| holds(k, truths)),
        PNode::Not(k) => holds(k, truths),
        PNode::Filter(_) | PNode::True => false,
    }
}

fn has_dismax(n: &PNode) -> bool {
    match n {
        PNode::DisMax(_) => true,
        PNode::And(ks) | PNode::Or(ks) => ks.iter().any(has_dismax),
        PNode::Not(k) => has_dismax(k),
        PNode::Leaf(_) | PNode::Filter(_) | PNode::True => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::oracle::{self, Row};
    use crate::{Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, Params, Part, PositionGaps, Pred, Query, SchemaId};

    fn schema(params: &[(f64, f64)]) -> Schema {
        let fields = params
            .iter()
            .map(|&(k1, b)| {
                let mut f = FieldSpec::new(Analyzer::whitespace());
                (f.positions, f.gaps, f.params) = (true, PositionGaps::Collapse, Params { k1, b });
                f
            })
            .collect();
        Schema::new(SchemaId { base: 9, paths: 0 }, fields, vec![ColumnSpec::new(ColumnKind::Int, false)])
    }

    fn build_rows(s: &Schema, rows: &[Row]) -> Part {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
            let texts: Vec<Option<TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| TextValue::Many(e))).collect();
            b.add_row(r.id, &texts, &r.values).unwrap();
        }
        let seg = b.finish().unwrap();
        let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
        Part::new(seg, Some(ex))
    }

    fn rng(mut s: u64) -> impl FnMut() -> u64 {
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    fn unit(x: u64) -> f64 {
        (x >> 11) as f64 / (1u64 << 53) as f64
    }

    fn oracle_scores(rows: &[Row], s: &Schema, p: &Pred) -> HashMap<u64, f64> {
        oracle::search(rows, s, p, &[]).into_iter().collect()
    }

    /// Every match of `search`, with its leaves' values.
    fn matches(search: &Search) -> Vec<(u64, Vec<Truth>)> {
        let mut c = search.clone().cursor();
        let mut out = Vec::new();
        while let Some(h) = c.next() {
            out.push((h.unwrap().0, c.leaves().to_vec()));
        }
        out
    }

    /// Row `id`'s score under `r`.
    fn score(r: &Rescore, rows: &[Row], id: u64, truths: &[Truth], k1: Option<f64>, b: Option<f64>) -> f32 {
        let row = rows.iter().find(|x| x.id == id).unwrap();
        let els: Vec<Option<Vec<&str>>> = row.texts.iter().map(|t| t.as_ref().map(|v| v.iter().map(String::as_str).collect())).collect();
        r.score(truths, &|f| els.get(f as usize).and_then(Option::as_ref).map(|v| TextValue::Many(v)), k1, b).unwrap()
    }

    fn leaf(field: u16, q: Query) -> Pred {
        Pred::Leaf { field, query: q, weight: Weighting::Bm25 }
    }

    fn t(w: &str) -> Query {
        Query::Term(w.into())
    }

    fn vocab() -> Vec<String> {
        (0..30).map(|i| format!("t{i}")).collect()
    }

    #[test]
    fn rescore_equals_oracle() {
        let base = schema(&[(1.2, 0.75), (1.2, 0.75)]);
        let rows = oracle::random_rows(21, &base, 300);
        let parts = vec![build_rows(&base, &rows)];
        let mut next = rng(0x5eed);
        let (mut checked, mut dismax) = (0, 0);
        for seed in 0..2000 {
            let p = oracle::random_pred(seed, &base, &vocab());
            let Ok(search) = Search::new(parts.clone(), p.clone()) else { continue };
            let (k1, b) = (unit(next()) * 10000.0, unit(next()));
            let want = oracle_scores(&rows, &schema(&[(k1, b), (k1, b)]), &p);
            let r = Rescore::new(&search, &base, &Policy::default(), &[]).unwrap();
            let got = matches(&search);
            assert_eq!(got.len(), want.len(), "{p:?}");
            for (id, truths) in got {
                assert_eq!(score(&r, &rows, id, &truths, Some(k1), Some(b)).to_bits(), (want[&id] as f32).to_bits(), "{p:?} k1 {k1} b {b} row {id}");
                checked += 1;
            }
            dismax += format!("{p:?}").contains("DisMax") as usize;
        }
        assert!(checked > 10_000 && dismax > 100, "{checked} rows, {dismax} dis-max predicates: a weak test");
    }

    /// `score_at` and `explain_at` (the index's tf and lengths) equal `score` and `explain` (the
    /// row's text analyzed) bit for bit: two text fields with NULLs, arrays and excluded rows,
    /// two parts, every policy shape, random k1/b.
    #[test]
    fn index_equals_text() {
        let base = schema(&[(1.2, 0.75), (0.9, 0.3)]);
        let rows = oracle::random_rows(27, &base, 400);
        let (a, b): (Vec<Row>, Vec<Row>) = rows.iter().cloned().partition(|r| r.id % 3 == 0);
        let parts = vec![build_rows(&base, &a), build_rows(&base, &b)];
        let mut next = rng(0xa7);
        let policies = [
            Policy::default(),
            Policy { dense_ratio: Some(0.2), stop_words: vec!["t3".into()], edit: None },
            Policy { edit: Some(TermEdit::Add(vec!["t5 t1".into()])), ..Policy::default() },
            Policy { dense_ratio: Some(0.1), stop_words: Vec::new(), edit: Some(TermEdit::Replace(vec!["t2 t9".into()])) },
        ];
        let (mut checked, mut parts_seen) = (0, [false; 2]);
        for seed in 0..600 {
            let p = oracle::random_pred(9000 + seed, &base, &vocab());
            let Ok(search) = Search::new(parts.clone(), p.clone()) else { continue };
            let policy = &policies[seed as usize % policies.len()];
            let Ok(r) = Rescore::new(&search, &base, policy, &[]) else { continue };
            let kb = [(None, None), (Some(unit(next()) * 100.0), Some(unit(next())))][seed as usize % 2];
            let mut c = search.clone().with_rows().cursor();
            while let Some(h) = c.next() {
                let id = h.unwrap().0;
                let at = c.row().expect("a row of a cursor with_rows");
                parts_seen[at.part as usize] = true;
                let truths = c.leaves().to_vec();
                assert_eq!(r.score_at(&truths, at, kb.0, kb.1).unwrap().to_bits(), score(&r, &rows, id, &truths, kb.0, kb.1).to_bits(), "{p:?} {policy:?} {kb:?} row {id}");
                let row = rows.iter().find(|x| x.id == id).unwrap();
                let els: Vec<Option<Vec<&str>>> = row.texts.iter().map(|t| t.as_ref().map(|v| v.iter().map(String::as_str).collect())).collect();
                let text = |f: u16| els.get(f as usize).and_then(Option::as_ref).map(|v| TextValue::Many(v));
                assert_eq!(r.explain_at(&truths, at, kb.0, kb.1).unwrap(), r.explain(&truths, &text, kb.0, kb.1).unwrap(), "{p:?} row {id}");
                checked += 1;
            }
        }
        assert!(checked > 10_000 && parts_seen == [true; 2], "{checked} rows: a weak test");
    }

    #[test]
    fn term_add_counts_once() {
        let s = schema(&[(1.2, 0.75)]);
        let rows = oracle::random_rows(22, &s, 400);
        let parts = vec![build_rows(&s, &rows)];
        let search = Search::new(parts, Pred::And(vec![leaf(0, t("t1")), leaf(0, t("t2"))])).unwrap();
        let add = Rescore::new(&search, &s, &Policy { edit: Some(TermEdit::Add(vec!["t5 t1".into()])), ..Policy::default() }, &[]).unwrap();
        let plain = Rescore::new(&search, &s, &Policy::default(), &[]).unwrap();
        let want = oracle_scores(&rows, &s, &Pred::And(vec![leaf(0, t("t1")), leaf(0, t("t2")), leaf(0, t("t5"))]));
        let mut with_t5 = 0;
        for (id, truths) in matches(&search) {
            match want.get(&id) {
                Some(w) => {
                    assert_eq!(score(&add, &rows, id, &truths, None, None).to_bits(), (*w as f32).to_bits(), "row {id}");
                    with_t5 += 1;
                }
                None => assert_eq!(score(&add, &rows, id, &truths, None, None).to_bits(), score(&plain, &rows, id, &truths, None, None).to_bits(), "row {id}"),
            }
        }
        assert!(with_t5 > 5, "{with_t5} rows hold t5");
        assert_eq!(add.weights(), [(0, "t1", 1.0), (0, "t2", 1.0), (0, "t5", 1.0)]);
    }

    #[test]
    fn stop_word_not_readded() {
        let s = schema(&[(1.2, 0.75)]);
        let rows = oracle::random_rows(23, &s, 400);
        let parts = vec![build_rows(&s, &rows)];
        let search = Search::new(parts, leaf(0, Query::Or(vec![t("t1"), t("t5")]))).unwrap();
        let stop = Policy { dense_ratio: Some(2.0), stop_words: vec!["t5".into()], edit: None };
        let readd = Policy { edit: Some(TermEdit::Add(vec!["t5".into()])), ..stop.clone() };
        let (a, b) = (Rescore::new(&search, &s, &stop, &[]).unwrap(), Rescore::new(&search, &s, &readd, &[]).unwrap());
        assert!(a.elided(0, "t5") && b.elided(0, "t5") && !a.elided(0, "t1"));
        assert_eq!(b.weights(), [(0, "t1", 1.0)]);
        let t1 = oracle_scores(&rows, &s, &leaf(0, t("t1")));
        for (id, truths) in matches(&search) {
            let got = score(&b, &rows, id, &truths, None, None);
            assert_eq!(got.to_bits(), score(&a, &rows, id, &truths, None, None).to_bits(), "row {id}");
            assert_eq!(got.to_bits(), t1.get(&id).map_or(0.0f32, |&w| w as f32).to_bits(), "row {id}: t1's score alone");
        }
    }

    #[test]
    fn dense_dropped_unless_pinned() {
        let s = schema(&[(1.2, 0.75)]);
        let rows = oracle::random_rows(24, &s, 400);
        let parts = vec![build_rows(&s, &rows)];
        let q = Query::Or(vec![t("t0"), Query::Boost(Box::new(t("t1")), 1.0)]);
        let pinned: Vec<HashSet<String>> = vec![q.pinned_terms().into_iter().map(str::to_string).collect()];
        let search = Search::new(parts, leaf(0, q)).unwrap();
        let r = Rescore::new(&search, &s, &Policy { dense_ratio: Some(0.0), ..Policy::default() }, &pinned).unwrap();
        assert!(r.elided(0, "t0") && !r.elided(0, "t1"), "t^1.0 counts as pinned");
        let t1 = oracle_scores(&rows, &s, &leaf(0, Query::Boost(Box::new(t("t1")), 1.0)));
        let mut seen = 0;
        for (id, truths) in matches(&search) {
            assert_eq!(score(&r, &rows, id, &truths, None, None).to_bits(), t1.get(&id).map_or(0.0f32, |&w| w as f32).to_bits(), "row {id}");
            seen += t1.contains_key(&id) as usize;
        }
        assert!(seen > 10, "{seen}");
    }

    #[test]
    fn empty_row_scores_zero() {
        let s = schema(&[(1.2, 0.75)]);
        let rows = oracle::random_rows(25, &s, 300);
        let parts = vec![build_rows(&s, &rows)];
        let search = Search::new(parts, leaf(0, Query::Or(vec![t("t0"), t("t1"), t("t2")]))).unwrap();
        let r = Rescore::new(&search, &s, &Policy { dense_ratio: Some(0.0), ..Policy::default() }, &[]).unwrap();
        let got = matches(&search);
        assert!(got.len() > 50);
        for (id, truths) in got {
            assert_eq!(score(&r, &rows, id, &truths, None, None).to_bits(), 0, "row {id}");
        }
    }

    #[test]
    fn k1_only_keeps_each_b() {
        let s = schema(&[(1.2, 0.75), (1.2, 0.3)]);
        let rows = oracle::random_rows(26, &s, 300);
        let parts = vec![build_rows(&s, &rows)];
        let over = schema(&[(2.0, 0.75), (2.0, 0.3)]);
        let mut checked = 0;
        for seed in 0..300 {
            let p = oracle::random_pred(5000 + seed, &s, &vocab());
            let Ok(search) = Search::new(parts.clone(), p.clone()) else { continue };
            let want = oracle_scores(&rows, &over, &p);
            let r = Rescore::new(&search, &s, &Policy::default(), &[]).unwrap();
            for (id, truths) in matches(&search) {
                assert_eq!(score(&r, &rows, id, &truths, Some(2.0), None).to_bits(), (want[&id] as f32).to_bits(), "{p:?} row {id}");
                checked += 1;
            }
        }
        assert!(checked > 1_000, "{checked}");
        let e = check_params(Some(10000.5), None).unwrap_err();
        assert!(matches!(crate::diagnostic(&e), Some(crate::Diagnostic::Refused { id: "value-out-of-range", .. })), "{e}");
        assert!(check_params(None, Some(1.5)).is_err() && check_params(Some(10000.0), Some(1.0)).is_ok());
    }
}
