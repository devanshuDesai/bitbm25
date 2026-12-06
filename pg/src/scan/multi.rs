//! Multi-source plans (spec "Several indexes and other Postgres indexes in one scan"): a scan's
//! sources (the cover's bitbm25 indexes, filter sources, bitmap sources), which atoms of the
//! logical tree each owns, and the two streamed forms over them — intersect (a driving set's rows,
//! the other sources probed) and union (every source's rows) — with each source's search tree and
//! the plan's implied leaves. Execution is `multi_exec`.

use crate::scan::pred::{PlanPred, Tree};

/// One source of a multi-source scan. Sources `0..n` are bitbm25 indexes (source 0 the scan's
/// `index`, source k its `sources[k - 1]`); bitmap sources follow them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Source {
    Index { holds_every_row: bool },
    /// Other Postgres indexes' bitmap over residual atoms (`clauses`, the tree's residual
    /// numbers), its plan `custom_plans[plan]` (u16::MAX: this plan doesn't read it); `text` and
    /// `indexes` for EXPLAIN.
    Bitmap { clauses: Vec<u16>, plan: u16, text: String, indexes: Vec<pg_sys::Oid> },
}

use pgrx::pg_sys;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Form {
    Intersect { driving: Vec<u8> },
    Union,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MultiPlan {
    pub(crate) sources: Vec<Source>,
    pub(crate) form: Form,
    /// Top-k by score across sources (Task 19): NRA (intersect) or TA (union).
    pub(crate) nra: bool,
    /// Column keys streamed in one driving source's order (Task 19).
    pub(crate) key_source: Option<u8>,
}

impl MultiPlan {
    pub(crate) fn encode(&self, o: &mut Vec<u8>) {
        o.extend_from_slice(&(self.sources.len() as u16).to_le_bytes());
        for s in &self.sources {
            match s {
                Source::Index { holds_every_row } => o.extend_from_slice(&[0, *holds_every_row as u8]),
                Source::Bitmap { clauses, plan, text, indexes } => {
                    o.push(1);
                    o.extend_from_slice(&(clauses.len() as u16).to_le_bytes());
                    clauses.iter().for_each(|c| o.extend_from_slice(&c.to_le_bytes()));
                    o.extend_from_slice(&plan.to_le_bytes());
                    o.extend_from_slice(&(indexes.len() as u16).to_le_bytes());
                    indexes.iter().for_each(|i| o.extend_from_slice(&i.to_u32().to_le_bytes()));
                    o.extend_from_slice(&(text.len() as u32).to_le_bytes());
                    o.extend_from_slice(text.as_bytes());
                }
            }
        }
        match &self.form {
            Form::Intersect { driving } => {
                o.push(0);
                o.extend_from_slice(&(driving.len() as u16).to_le_bytes());
                o.extend_from_slice(driving);
            }
            Form::Union => o.push(1),
        }
        o.push(self.nra as u8);
        o.extend_from_slice(&self.key_source.map_or(u16::MAX, u16::from).to_le_bytes());
    }

    pub(crate) fn decode(take: &mut dyn FnMut(usize) -> Vec<u8>) -> MultiPlan {
        let u16_ = |t: &mut dyn FnMut(usize) -> Vec<u8>| u16::from_le_bytes(t(2).try_into().unwrap());
        let n = u16_(take);
        let sources = (0..n)
            .map(|_| match take(1)[0] {
                0 => Source::Index { holds_every_row: take(1)[0] != 0 },
                1 => {
                    let nc = u16_(take);
                    let clauses = (0..nc).map(|_| u16_(take)).collect();
                    let plan = u16_(take);
                    let ni = u16_(take);
                    let indexes = (0..ni).map(|_| pg_sys::Oid::from(u32::from_le_bytes(take(4).try_into().unwrap()))).collect();
                    let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
                    Source::Bitmap { clauses, plan, text: String::from_utf8_lossy(&take(len)).into_owned(), indexes }
                }
                b => panic!("a multi-source plan's source tag {b}"),
            })
            .collect();
        let form = match take(1)[0] {
            0 => {
                let n = u16_(take) as usize;
                Form::Intersect { driving: take(n) }
            }
            1 => Form::Union,
            b => panic!("a multi-source plan's form tag {b}"),
        };
        let nra = take(1)[0] != 0;
        let key_source = Some(u16_(take)).filter(|&k| k != u16::MAX).map(|k| k as u8);
        MultiPlan { sources, form, nra, key_source }
    }

    /// The bitbm25 sources the scan searches: the driving ones (intersect) or every one owning a
    /// leaf or a positive filter (union).
    pub(crate) fn streamed(&self, tree: &Tree) -> Vec<u8> {
        let n = self.sources.iter().filter(|s| matches!(s, Source::Index { .. })).count();
        match &self.form {
            Form::Intersect { driving } => driving.iter().copied().filter(|&k| (k as usize) < n).collect(),
            Form::Union => numbers(n).filter(|&k| union_atoms(tree, k, &self.sources).next().is_some()).collect(),
        }
    }

    /// The bitmap sources the scan reads: the driving ones (intersect) or every one (union).
    pub(crate) fn bitmaps(&self) -> Vec<u8> {
        numbers(self.sources.len())
            .filter(|&k| {
                matches!(self.sources[k as usize], Source::Bitmap { .. })
                    && match &self.form {
                        Form::Intersect { driving } => driving.contains(&k),
                        Form::Union => true,
                    }
            })
            .collect()
    }

    /// The bitbm25 sources not searched whose leaves are probed per candidate (intersect).
    pub(crate) fn probed(&self, tree: &Tree) -> Vec<u8> {
        let Form::Intersect { driving } = &self.form else { return Vec::new() };
        let n = self.sources.iter().filter(|s| matches!(s, Source::Index { .. })).count();
        numbers(n).filter(|k| !driving.contains(k) && tree.leaves.iter().any(|l| l.source == *k && l.in_tree)).collect()
    }
}

/// Source numbers `0..n` (a plan has at most 256 sources: `n` itself never fits a u8).
pub(crate) fn numbers(n: usize) -> impl Iterator<Item = u8> {
    debug_assert!(n <= 256);
    (0..n).map(|k| k as u8)
}

/// The source an atom belongs to: a leaf's index, a filter's, a residual's bitmap; None for any
/// other atom (a residual with no bitmap source, True, False).
pub(crate) fn owner(p: &PlanPred, tree: &Tree, sources: &[Source]) -> Option<u8> {
    match p {
        PlanPred::Leaf(i) | PlanPred::Absent(i) => Some(tree.leaves[*i as usize].source),
        PlanPred::Filter { src, .. } => Some(*src),
        PlanPred::Not(c) => owner(c, tree, sources),
        PlanPred::Residual { clause, .. } => sources.iter().position(|s| matches!(s, Source::Bitmap { clauses, .. } if clauses.contains(clause))).map(|k| k as u8),
        _ => None,
    }
}

/// Whether every atom under `p` (at least one) belongs to `src`.
pub(crate) fn homogeneous(p: &PlanPred, tree: &Tree, src: u8, sources: &[Source]) -> bool {
    match p {
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => !v.is_empty() && v.iter().all(|c| homogeneous(c, tree, src, sources)),
        atom => owner(atom, tree, sources) == Some(src),
    }
}

/// Union-narrowing (spec "Union"): a positive atom with a source narrows; `Not`, `True` and an
/// atom no source answers don't; `And` narrows if a child does, `Or` and dis-max if all do.
pub(crate) fn union_narrowing(p: &PlanPred, tree: &Tree, sources: &[Source]) -> bool {
    match p {
        PlanPred::And(v) => v.iter().any(|c| union_narrowing(c, tree, sources)),
        PlanPred::Or(v) | PlanPred::DisMax(v) => !v.is_empty() && v.iter().all(|c| union_narrowing(c, tree, sources)),
        PlanPred::False => true,
        PlanPred::Not(_) | PlanPred::True => false,
        atom => owner(atom, tree, sources).is_some(),
    }
}

fn top(tree: &Tree) -> &[PlanPred] {
    match &tree.pred {
        PlanPred::And(v) => v,
        p => std::slice::from_ref(p),
    }
}

/// Source `src`'s top-level conjuncts (`T_i`).
pub(crate) fn owned_conjuncts<'a>(tree: &'a Tree, src: u8, sources: &'a [Source]) -> impl Iterator<Item = (usize, &'a PlanPred)> + 'a {
    top(tree).iter().enumerate().filter(move |(_, c)| homogeneous(c, tree, src, sources))
}

/// Whether source `src` may drive an intersect (spec): it owns a top-level conjunct, and each one
/// it owns narrows by 0b's rule for its index (`admits_every_row_given`: on a text-only index an
/// `==> ANY` whose array isn't a non-empty constant counts as TRUE anywhere under its NOT).
pub(crate) fn may_drive(tree: &Tree, src: u8, sources: &[Source]) -> bool {
    let holds = match &sources[src as usize] {
        Source::Index { holds_every_row } => *holds_every_row,
        Source::Bitmap { .. } => return owned_conjuncts(tree, src, sources).next().is_some(),
    };
    let mut any = false;
    for (_, c) in owned_conjuncts(tree, src, sources) {
        any = true;
        let one = Tree { pred: PlanPred::And(vec![c.clone()]), leaves: tree.leaves.clone(), residuals: Vec::new(), implied: Vec::new() };
        if one.admits_every_row_given(holds) {
            return false;
        }
    }
    any
}

/// Every leaf node of `src` in `p`, in tree order.
fn leaves_of<'a>(p: &'a PlanPred, tree: &Tree, src: u8, out: &mut Vec<&'a PlanPred>) {
    match p {
        PlanPred::Leaf(i) | PlanPred::Absent(i) if tree.leaves[*i as usize].source == src => out.push(p),
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| leaves_of(c, tree, src, out)),
        PlanPred::Not(c) => leaves_of(c, tree, src, out),
        _ => {}
    }
}

/// Source `src`'s atoms in a union: each of its leaves, and each of its filters not under a NOT.
fn union_atoms<'a>(tree: &'a Tree, src: u8, sources: &'a [Source]) -> impl Iterator<Item = PlanPred> + 'a {
    fn walk(p: &PlanPred, tree: &Tree, src: u8, sources: &[Source], out: &mut Vec<PlanPred>) {
        match p {
            PlanPred::Leaf(i) | PlanPred::Absent(i) if tree.leaves[*i as usize].source == src => out.push(p.clone()),
            PlanPred::Filter { src: s, .. } if *s == src => out.push(p.clone()),
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| walk(c, tree, src, sources, out)),
            // a NOT's leaf is a leaf of the source (its value comes from the source's rows); a
            // NOT's filter is only a qual
            PlanPred::Not(c) if matches!(**c, PlanPred::Leaf(_) | PlanPred::Absent(_)) => walk(c, tree, src, sources, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&tree.pred, tree, src, sources, &mut out);
    out.into_iter()
}

/// `Pred_i` (spec): intersect `And(T_i ∪ {Or(R_i ∪ {True})})` (the `Or` only with other leaves);
/// union `Or(each leaf of i, each positive filter of i)`.
pub(crate) fn source_pred(tree: &Tree, src: u8, form: &Form, sources: &[Source]) -> PlanPred {
    match form {
        Form::Intersect { .. } => {
            let mut t: Vec<PlanPred> = owned_conjuncts(tree, src, sources).map(|(_, c)| c.clone()).collect();
            let (mut held, mut all) = (Vec::new(), Vec::new());
            t.iter().for_each(|c| leaves_of(c, tree, src, &mut held));
            leaves_of(&tree.pred, tree, src, &mut all);
            let mut r: Vec<PlanPred> = all.into_iter().filter(|l| !held.contains(l)).cloned().collect();
            if !r.is_empty() {
                r.push(PlanPred::True);
                t.push(PlanPred::Or(r));
            }
            PlanPred::And(t)
        }
        Form::Union => PlanPred::Or(union_atoms(tree, src, sources).collect()),
    }
}

/// The plan's implied leaves (spec "Implied leaves per plan"): the top-level leaves of driving
/// bitbm25 sources; none in a union.
pub(crate) fn implied_for(tree: &Tree, form: &Form, sources: &[Source]) -> Vec<u16> {
    let Form::Intersect { driving } = form else { return Vec::new() };
    top(tree)
        .iter()
        .filter_map(|c| match c {
            PlanPred::Leaf(i) if tree.implied.contains(i) && driving.contains(&tree.leaves[*i as usize].source) && matches!(sources[tree.leaves[*i as usize].source as usize], Source::Index { .. }) => Some(*i),
            _ => None,
        })
        .collect()
}

/// The sources that may drive an intersect (empty: the form doesn't apply).
pub(crate) fn drivers(tree: &Tree, sources: &[Source]) -> Vec<u8> {
    numbers(sources.len()).filter(|&k| may_drive(tree, k, sources)).collect()
}

/// Whether the union form applies: the tree is union-narrowing.
pub(crate) fn union_applies(tree: &Tree, sources: &[Source]) -> bool {
    union_narrowing(&tree.pred, tree, sources)
}

/// Each filter's source renumbered by `map` (a filter source left out of the plan never has one).
pub(crate) fn renumber_filters(p: &mut PlanPred, map: &[u8]) {
    match p {
        PlanPred::Filter { src, .. } => *src = map[*src as usize],
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter_mut().for_each(|c| renumber_filters(c, map)),
        PlanPred::Not(c) => renumber_filters(c, map),
        _ => {}
    }
}

/// Whether any filter of `p` is on source `src`.
pub(crate) fn has_filter_of(p: &PlanPred, src: u8) -> bool {
    match p {
        PlanPred::Filter { src: s, .. } => *s == src,
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().any(|c| has_filter_of(c, src)),
        PlanPred::Not(c) => has_filter_of(c, src),
        _ => false,
    }
}

/// The residual atoms another Postgres index may answer, by clause number: each residual not
/// under a NOT, an OR of residuals as one group (one BitmapOr).
pub(crate) fn bitmap_groups(p: &PlanPred) -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    fn walk(p: &PlanPred, out: &mut Vec<Vec<u16>>) {
        match p {
            PlanPred::Residual { clause, .. } => out.push(vec![*clause]),
            PlanPred::Or(v) if v.iter().all(|c| matches!(c, PlanPred::Residual { .. })) => out.push(v.iter().map(|c| if let PlanPred::Residual { clause, .. } = c { *clause } else { unreachable!() }).collect()),
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| walk(c, out)),
            _ => {}
        }
    }
    walk(p, &mut out);
    out
}

/// The cheapest BitmapHeapPath answering `clause` (a residual atom, or an OR of them) from
/// other Postgres indexes of `rel` with `amgetbitmap` (spec "Bitmap sources"), and the indexes it
/// reads; None when none answers it. The relation's `IndexOptInfo` and restriction lists are never
/// edited.
pub(crate) unsafe fn bitmap_source(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, clause: *mut pg_sys::Node, level: u32) -> Option<(*mut pg_sys::Path, Vec<pg_sys::Oid>)> {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let qual = bitmap_qual(root, rel, clause, level)?;
        let mut indexes = Vec::new();
        path_indexes(qual, &mut indexes);
        Some((pg_sys::create_bitmap_heap_path(root, rel, qual, std::ptr::null_mut(), 1.0, 0).cast(), indexes))
    }
}

unsafe fn path_indexes(p: *mut pg_sys::Path, out: &mut Vec<pg_sys::Oid>) {
    // SAFETY: a bitmap qual path `bitmap_qual` made.
    unsafe {
        match (*p).type_ {
            pg_sys::NodeTag::T_IndexPath => {
                let o = (*(*p.cast::<pg_sys::IndexPath>()).indexinfo).indexoid;
                if !out.contains(&o) {
                    out.push(o);
                }
            }
            pg_sys::NodeTag::T_BitmapOrPath => {
                for c in pgrx::PgList::<pg_sys::Path>::from_pg((*p.cast::<pg_sys::BitmapOrPath>()).bitmapquals).iter_ptr() {
                    path_indexes(c, out);
                }
            }
            _ => {}
        }
    }
}

/// The least f32 at or above `x`.
fn round_up(x: f64) -> f32 {
    let f = x as f32;
    if f64::from(f) < x { f.next_up() } else { f }
}

/// Σ f64(next_up(last_s)) over the sources, × (1 + (n + 1)·2^-52), n the plan's leaf count,
/// rounded toward +∞ to f32: never below the rounded score of any row it bounds (spec "Top-k").
pub(crate) fn bound_of(lasts: &[f32], n_leaves: usize) -> f32 {
    let sum: f64 = lasts.iter().map(|&l| f64::from(l.next_up())).sum();
    round_up(sum * (1.0 + (n_leaves as f64 + 1.0) * f64::EPSILON))
}

/// Whether a query scores some term with a negative weight (any boost below zero: nested boosts
/// multiply, and refusing the sign of one factor is the simple safe side).
fn negative_query(q: &bitbm25::Query) -> bool {
    use bitbm25::Query;
    match q {
        Query::Boost(q, w) => *w < 0.0 || negative_query(q),
        Query::And(v) | Query::Or(v) | Query::AtLeast { kids: v, .. } => v.iter().any(negative_query),
        Query::Not(q) => negative_query(q),
        // terms, patterns and spans (whose slots hold terms) score with the boosts above them;
        // an unscored query scores nothing
        _ => false,
    }
}

/// Whether an engine predicate holds a leaf scoring below zero: a negative constant or boost
/// (ruling 19: found at execution, the scan collects and sorts instead of NRA or TA).
pub(crate) fn negative(p: &bitbm25::Pred) -> bool {
    use bitbm25::{Pred, Weighting};
    match p {
        Pred::Leaf { query, weight, .. } => matches!(weight, Weighting::Constant(c) if *c < 0.0) || negative_query(query),
        Pred::And(v) | Pred::Or(v) | Pred::DisMax(v) => v.iter().any(negative),
        Pred::Not(c) => negative(c),
        _ => false,
    }
}

/// Planning (spec "Top-k"): no DisMax whose children lie in different sources, every
/// LeafEntry.weight ≥ 0, and every constant query text (`const_texts`) parses with no negative
/// boost or constant (a text that doesn't parse: no; the scan raises its error); a non-constant
/// text is decided at execution (ruling 19). Texts parse with a whitespace analyzer: a boost is
/// syntax, and no word it boosts is dropped as a stopword would be.
pub(crate) fn nra_applies(tree: &Tree, const_texts: &[Option<&str>]) -> bool {
    fn sources(p: &PlanPred, tree: &Tree, out: &mut Vec<u8>) {
        match p {
            PlanPred::Leaf(i) | PlanPred::Absent(i) => out.push(tree.leaves[*i as usize].source),
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| sources(c, tree, out)),
            PlanPred::Not(c) => sources(c, tree, out),
            _ => {}
        }
    }
    fn cross(p: &PlanPred, tree: &Tree) -> bool {
        match p {
            PlanPred::DisMax(v) => {
                let mut s = Vec::new();
                sources(p, tree, &mut s);
                s.windows(2).any(|w| w[0] != w[1]) || v.iter().any(|c| cross(c, tree))
            }
            PlanPred::And(v) | PlanPred::Or(v) => v.iter().any(|c| cross(c, tree)),
            PlanPred::Not(c) => cross(c, tree),
            _ => false,
        }
    }
    let ok = |t: &str| match bitbm25::Query::parse_tin_leaf(&bitbm25::Analyzer::whitespace(), bitbm25::PositionGaps::Collapse, t, &bitbm25::TinqlOptions::default()) {
        Ok((q, w)) => !negative_query(&q) && !matches!(w, bitbm25::Weighting::Constant(c) if c < 0.0),
        Err(_) => false,
    };
    !cross(&tree.pred, tree) && tree.leaves.iter().all(|l| l.weight >= 0.0) && const_texts.iter().flatten().all(|t| ok(t))
}

/// Union TA's probes and bounds need every leaf in its source's atoms (a leaf under a NOT of
/// more than itself isn't one: a row its source doesn't return may hold it TRUE).
pub(crate) fn atoms_hold_every_leaf(tree: &Tree, sources: &[Source]) -> bool {
    numbers(sources.len()).all(|k| {
        let atoms: Vec<PlanPred> = union_atoms(tree, k, sources).collect();
        let mut all = Vec::new();
        leaves_of(&tree.pred, tree, k, &mut all);
        all.iter().all(|l| atoms.contains(l))
    })
}

/// Whether `rel` has an index a bitmap source may read: not bitbm25, with bitmap scans, its
/// predicate (if partial) implied by the query.
pub(crate) unsafe fn probe_indexes(rel: *mut pg_sys::RelOptInfo) -> bool {
    let am = crate::am::bitbm25_am();
    // SAFETY: the planner's index list of the relation.
    unsafe { pgrx::PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr().any(|i| (*i).relam != am && (*i).amhasgetbitmap && ((*i).indpred.is_null() || (*i).predOK)) }
}

/// The cheapest bitmap qual for `clause`: an index path over one atom, or a BitmapOr of each arm's.
/// `level`: the security level of the restriction it comes from. An index qual runs on every
/// row's index entry, before any security qual: an atom above the relation's lowest level must
/// be leakproof (Postgres's `restriction_is_securely_promotable`), else it stays a filter.
unsafe fn bitmap_qual(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, clause: *mut pg_sys::Node, level: u32) -> Option<*mut pg_sys::Path> {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        if (*clause).type_ == pg_sys::NodeTag::T_BoolExpr && (*clause.cast::<pg_sys::BoolExpr>()).boolop == pg_sys::BoolExprType::OR_EXPR {
            let mut arms = pgrx::PgList::<pg_sys::Path>::new();
            for a in pgrx::PgList::<pg_sys::Node>::from_pg((*clause.cast::<pg_sys::BoolExpr>()).args).iter_ptr() {
                arms.push(bitmap_qual(root, rel, a, level)?);
            }
            return Some(pg_sys::create_bitmap_or_path(root, rel, arms.into_pg()).cast());
        }
        // (make_restrictinfo decides `leakproof` for a level above 0)
        let rinfo = pg_sys::make_restrictinfo(root, clause.cast(), true, false, false, false, level, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        if !pg_sys::restriction_is_securely_promotable(rinfo, rel) {
            return None;
        }
        let am = crate::am::bitbm25_am();
        let mut best: Option<(*mut pg_sys::Path, f64)> = None;
        for index in pgrx::PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr() {
            if (*index).relam == am || !(*index).amhasgetbitmap || !((*index).indpred.is_null() || (*index).predOK) {
                continue;
            }
            for col in 0..(*index).nkeycolumns {
                let Some(ic) = index_clause(root, index, col, rinfo) else { continue };
                let mut l = pgrx::PgList::<pg_sys::IndexClause>::new();
                l.push(ic);
                let path = pg_sys::create_index_path(root, index, l.into_pg(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), pg_sys::ScanDirection::ForwardScanDirection, false, std::ptr::null_mut(), 1.0, false).cast::<pg_sys::Path>();
                let (mut cost, mut sel) = (0.0, 0.0);
                pg_sys::cost_bitmap_tree_node(path, &mut cost, &mut sel);
                if best.is_none_or(|b| cost < b.1) {
                    best = Some((path, cost));
                }
            }
        }
        best.map(|b| b.0)
    }
}

/// An IndexClause for `rinfo` on `index`'s column `col` (as Postgres's `match_clause_to_indexcol`
/// makes one): `col op c` or `c op col` (commuted) with op in the column's opfamily, `col = ANY
/// (array)` (`amsearcharray`), `col IS [NOT] NULL` (`amsearchnulls`); `c` a Const, Param or stable
/// expression without Vars, the collation the index's.
unsafe fn index_clause(root: *mut pg_sys::PlannerInfo, index: *mut pg_sys::IndexOptInfo, col: i32, rinfo: *mut pg_sys::RestrictInfo) -> Option<*mut pg_sys::IndexClause> {
    // SAFETY: the planner's index info and a planner clause.
    unsafe {
        let clause = (*rinfo).clause.cast::<pg_sys::Node>();
        let opfamily = *(*index).opfamily.add(col as usize);
        let idxcoll = *(*index).indexcollations.add(col as usize);
        let coll_ok = |c: pg_sys::Oid| idxcoll == pg_sys::InvalidOid || idxcoll == c;
        let free = |e: *mut pg_sys::Node| pg_sys::pull_varnos(root, e).is_null() && !pg_sys::contain_volatile_functions(e);
        let on = |e: *mut pg_sys::Node| pg_sys::match_index_to_operand(e, col, index);
        let make = |quals: *mut pg_sys::RestrictInfo| {
            let ic = pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexClause>()).cast::<pg_sys::IndexClause>();
            (*ic).type_ = pg_sys::NodeTag::T_IndexClause;
            (*ic).rinfo = rinfo;
            let mut l = pgrx::PgList::<pg_sys::RestrictInfo>::new();
            l.push(quals);
            (*ic).indexquals = l.into_pg();
            (*ic).lossy = false;
            (*ic).indexcol = col as pg_sys::AttrNumber;
            ic
        };
        match (*clause).type_ {
            pg_sys::NodeTag::T_OpExpr => {
                let op = clause.cast::<pg_sys::OpExpr>();
                let args = pgrx::PgList::<pg_sys::Node>::from_pg((*op).args);
                let (Some(l), Some(r), 2) = (args.get_ptr(0), args.get_ptr(1), args.len()) else { return None };
                if !coll_ok((*op).inputcollid) {
                    return None;
                }
                if on(l) && free(r) && pg_sys::op_in_opfamily((*op).opno, opfamily) {
                    return Some(make(rinfo));
                }
                let comm = pg_sys::get_commutator((*op).opno);
                if on(r) && free(l) && comm != pg_sys::InvalidOid && pg_sys::op_in_opfamily(comm, opfamily) {
                    return Some(make(pg_sys::commute_restrictinfo(rinfo, comm)));
                }
                None
            }
            pg_sys::NodeTag::T_ScalarArrayOpExpr => {
                let op = clause.cast::<pg_sys::ScalarArrayOpExpr>();
                let args = pgrx::PgList::<pg_sys::Node>::from_pg((*op).args);
                let (Some(l), Some(r)) = (args.get_ptr(0), args.get_ptr(1)) else { return None };
                ((*op).useOr && (*index).amsearcharray && coll_ok((*op).inputcollid) && on(l) && free(r) && pg_sys::op_in_opfamily((*op).opno, opfamily)).then(|| make(rinfo))
            }
            pg_sys::NodeTag::T_NullTest => {
                let nt = clause.cast::<pg_sys::NullTest>();
                (!(*nt).argisrow && (*index).amsearchnulls && on((*nt).arg.cast())).then(|| make(rinfo))
            }
            _ => None,
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: the intersect plan's driving set, by source name (`bitbm25.debug_multi_index =
    /// intersect` decides the form).
    pub(crate) static FORCE_DRIVING: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}
