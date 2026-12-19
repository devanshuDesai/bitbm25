//! Span expressions: where terms stand relative to one another in a row's field (TINQL's phrases
//! with gaps and slop, `NEAR/N`, `THEN/N`, `WITHIN`, the span relations and positional filters).
//!
//! A span's value in a row is a set of intervals `[s, e]` of positions (inclusive); the row matches
//! when it is non-empty. Every node's value is an antichain: the minimal intervals, under
//! inclusion, of its witnesses (Boldi and Vigna's minimal-interval semantics). Gap filters
//! (`Gaps`) keep those intervals of their operand's antichain whose gap count is in range; the gap
//! count of an `Ordered` interval is its width less the widths of the chain that reports it, and an
//! `Unordered` read by a gap filter is the union of `Ordered` over every distinct order of its
//! children (the disjoint form). See the query-language spec's table.
//!
//! Cost: `Or`, `Ordered`, `Unordered` and the filters are linear in the positions read (after a
//! sort); relations read both sides once. An `Unordered` read by a gap filter costs a factor of its
//! distinct child orders (k! for k children, at most 720; 2 for `NEAR/N`), as in Lead.
//!
//! `Span::compile` turns a span into a `Prog` over numbered slots; `Prog::eval` and
//! `Prog::intervals` evaluate it from each slot's positions in one row. The index scan, the
//! per-row `Matcher` and (later) highlights all evaluate spans through it. `brute` computes the
//! same table by enumeration, for tests.

use std::io;

use crate::Query;

/// A span expression over a field's positions.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Span {
    /// `[p, p]` for each position of a term the query matches: a `Term`, an `Unscored` pattern, or
    /// a fuzzy literal's `Or[Term, Unscored(Fuzzy)]`.
    Slot(Query),
    /// `[p, p]` where every one of these terms stands at `p` (tokens at one position).
    AllAt(Vec<Query>),
    /// The whole row, `[0, extent − 1]`, in a row with at least one term: TINQL's `*` as a
    /// relation's left side.
    Whole,
    /// Nothing.
    Empty,
    Or(Vec<Span>),
    /// One interval per child, each ending before the next starts.
    Ordered(Vec<Span>),
    /// One interval per child, in any order, overlapping allowed (distinct intervals for
    /// structurally equal children); read by a gap filter, the union of `Ordered` over the orders.
    Unordered(Vec<Span>),
    /// The intervals of `inner` whose gap count is in `lo..=hi`.
    Gaps { lo: u32, hi: u32, inner: Box<Span> },
    /// The intervals at most this wide.
    MaxWidth(u32, Box<Span>),
    /// The intervals inside the row's window (resolved against the row's length).
    Window(PosFilter, Box<Span>),
    /// Left intervals enclosing some right interval.
    Containing(Box<Span>, Box<Span>),
    /// Left intervals enclosed by some right interval.
    ContainedBy(Box<Span>, Box<Span>),
    NotContaining(Box<Span>, Box<Span>),
    NotContainedBy(Box<Span>, Box<Span>),
    /// Left intervals sharing a position with some right interval.
    Overlapping(Box<Span>, Box<Span>),
    NonOverlapping(Box<Span>, Box<Span>),
    /// Left intervals with some right interval starting later.
    Before(Box<Span>, Box<Span>),
    /// Left intervals with some right interval starting earlier.
    After(Box<Span>, Box<Span>),
}

/// TINQL's positional filters (`IN FIRST n WORDS` and so on), resolved per row from its length:
/// the number of terms the row emitted in the field, as Lead resolves them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosFilter {
    FirstWords(u32),
    FirstPct(u32),
    LastWords(u32),
    LastPct(u32),
    MiddlePct(u32),
    /// `IN WORDS a TO b`, counting words from 1.
    Words(u32, u32),
}

impl PosFilter {
    /// The window, inclusive, for a row of `len` terms; None when it is empty. All in u32, the
    /// percentage products saturating, as Lead computes them.
    pub(crate) fn window(self, len: u32) -> Option<(u32, u32)> {
        let pct = |p: u32| {
            let x = len.saturating_mul(p.min(100));
            x / 100 + (x % 100 != 0) as u32
        };
        match self {
            PosFilter::FirstWords(0) => None,
            PosFilter::FirstWords(n) => Some((0, n - 1)),
            PosFilter::FirstPct(p) => pct(p).checked_sub(1).map(|e| (0, e)),
            PosFilter::LastWords(n) if len == 0 || n == 0 => None,
            PosFilter::LastWords(n) => Some((len - n.min(len), len - 1)),
            PosFilter::LastPct(p) => match pct(p).min(len) {
                0 => None,
                c => Some((len - c, len - 1)),
            },
            PosFilter::MiddlePct(p) => {
                let y = len.saturating_mul(100 - p.min(100));
                let x = y / 200 + (y % 200 != 0) as u32;
                (len > x && len - x - 1 >= x).then(|| (x, len - x - 1))
            }
            PosFilter::Words(a, b) if a > b || b == 0 => None,
            PosFilter::Words(a, b) => Some((a.max(1) - 1, b - 1)),
        }
    }
}

/// Most children of an `Unordered` read by a gap filter: its disjoint form has one `Ordered` per
/// order of them (TINQL's `NEAR/N` builds two).
const MAX_DISJOINT: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rel {
    Containing,
    ContainedBy,
    NotContaining,
    NotContainedBy,
    Overlapping,
    NonOverlapping,
    Before,
    After,
}

#[derive(Clone, Debug)]
enum N {
    Slot(usize),
    AllAt(Vec<usize>),
    Whole,
    Empty,
    Or(Vec<usize>),
    Ordered(Vec<usize>),
    /// Children with how many times each (structurally equal ones grouped).
    Unordered(Vec<(usize, usize)>),
    /// The disjoint form: one child order per distinct order.
    Disjoint(Vec<Vec<usize>>),
    Gaps(u32, u32, usize),
    MaxWidth(u32, usize),
    Window(PosFilter, usize),
    Rel(Rel, usize, usize),
}

/// A span compiled over numbered slots (each slot one `Slot` query, or one member of an `AllAt`).
#[derive(Clone, Debug)]
pub(crate) struct Prog {
    nodes: Vec<N>,
    root: usize,
    disjoint: usize, // parts in all the disjoint forms' orders
}

/// Most parts the disjoint forms of one span may take in all (orders times children).
const MAX_DISJOINT_PARTS: usize = 1 << 16;

/// Each child's group: the index of the first child of the same shape (`shape`), found by
/// hashing, so many children cost linear time.
fn groups(ks: &[Span]) -> Vec<usize> {
    let mut first: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    ks.iter().enumerate().map(|(i, k)| *first.entry(shape(k)).or_insert(i)).collect()
}

/// A span's structure, without its `Unscored` and `Boost` wrappers (neither changes which
/// positions a slot matches): two children of an `Unordered` of the same shape are "structurally
/// equal" and take distinct intervals, so `(a^2 AND a) WITHIN 2` needs two `a`s, and an `AT
/// LEAST` copy (unscored) groups with the item it copies.
pub(crate) fn shape(s: &Span) -> String {
    let mut s = s.clone();
    s.clear_src();
    format!("{s:?}")
}

/// After expansion: keeps children of an `Unordered` that were not structurally equal before
/// (`before`) apart, though their expansions (`after`) may now be (`ab*` and `abc*` both become
/// `abc`), by wrapping groups in single-child `Or`s, which match alike. Children equal before stay
/// equal (expansion is deterministic), so the index, the matcher and the oracle group alike.
///
/// One pass: each child's shape is its core (its leading single-child `Or`s taken off) and how many
/// of those it had; within one core, each group before gets its own count (the smallest free one
/// at or above its own), so no two groups meet. The result is verified, and an error returned if
/// the grouping still differs (it can't: a failure here is a bug, refused rather than answered).
pub(crate) fn keep_groups(before: &[Span], after: &mut [Span]) -> io::Result<()> {
    let gb = groups(before);
    // (core shape, single-child Ors around it) per child
    let core = |s: &Span| {
        let (mut s, mut depth) = (s, 0usize);
        while let Span::Or(ks) = s {
            match ks.as_slice() {
                [k] => (s, depth) = (k, depth + 1),
                _ => break,
            }
        }
        (shape(s), depth)
    };
    let cores: Vec<(String, usize)> = after.iter().map(core).collect();
    // per core, the depths taken; per group before, the depth it gets
    let mut taken: std::collections::HashMap<&str, std::collections::HashSet<usize>> = std::collections::HashMap::new();
    let mut depth = vec![0usize; after.len()];
    for i in (0..after.len()).filter(|&i| gb[i] == i) {
        let used = taken.entry(cores[i].0.as_str()).or_default();
        let mut d = cores[i].1;
        while used.contains(&d) {
            d += 1;
        }
        used.insert(d);
        depth[i] = d;
    }
    for i in 0..after.len() {
        for _ in cores[i].1..depth[gb[i]] {
            after[i] = Span::Or(vec![std::mem::replace(&mut after[i], Span::Empty)]);
        }
    }
    match groups(after) == gb {
        true => Ok(()),
        false => Err(crate::refuse("internal-span-groups", "an unordered span's groups changed in expansion")),
    }
}

impl Span {
    /// Compiles this span, numbering its slots through `slot` (called once per `Slot` query and
    /// per `AllAt` member, in a fixed walk order). Fails on an `Unordered` of more than 6 children
    /// under a gap filter.
    pub(crate) fn compile(&self, slot: &mut dyn FnMut(&Query) -> usize) -> io::Result<Prog> {
        let mut p = Prog { nodes: Vec::new(), root: 0, disjoint: 0 };
        let mut numbered = |q: &Query, _: &mut Prog| slot(q);
        p.root = p.add(self, false, &mut numbered)?;
        Ok(p)
    }

    /// Calls `f` with each slot query (and each `AllAt` member), in the order `compile` numbers
    /// them.
    pub(crate) fn each_query(&self, f: &mut dyn FnMut(&Query) -> io::Result<()>) -> io::Result<()> {
        match self {
            Span::Slot(q) => f(q),
            Span::AllAt(qs) => qs.iter().try_for_each(|q| f(q)),
            s => s.kids().into_iter().try_for_each(|k| k.each_query(f)),
        }
    }

    /// Calls `f` with each slot query on a positive side: not the excluded side of a negated
    /// relation, whose occurrences score nothing.
    pub(crate) fn each_positive<'s>(&'s self, f: &mut dyn FnMut(&'s Query)) {
        match self {
            Span::Slot(q) => f(q),
            Span::AllAt(qs) => qs.iter().for_each(|q| f(q)),
            Span::NotContaining(a, _) | Span::NotContainedBy(a, _) | Span::NonOverlapping(a, _) => a.each_positive(f),
            s => s.kids().into_iter().for_each(|k| k.each_positive(f)),
        }
    }

    /// This span with every `Unscored` source cleared (see `shape`).
    pub(crate) fn clear_src(&mut self) {
        match self {
            Span::Slot(q) => q.clear_src(),
            Span::AllAt(qs) => qs.iter_mut().for_each(Query::clear_src),
            Span::Whole | Span::Empty => {}
            Span::Or(ks) | Span::Ordered(ks) | Span::Unordered(ks) => ks.iter_mut().for_each(Span::clear_src),
            Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => inner.clear_src(),
            Span::Containing(a, b) | Span::ContainedBy(a, b) | Span::NotContaining(a, b) | Span::NotContainedBy(a, b) | Span::Overlapping(a, b) | Span::NonOverlapping(a, b) | Span::Before(a, b) | Span::After(a, b) => {
                a.clear_src();
                b.clear_src();
            }
        }
    }

    /// The slot queries (and `AllAt` members), in the order `compile` numbers them.
    pub(crate) fn slot_queries(&self) -> Vec<&Query> {
        let mut out = Vec::new();
        fn walk<'s>(s: &'s Span, out: &mut Vec<&'s Query>) {
            match s {
                Span::Slot(q) => out.push(q),
                Span::AllAt(qs) => out.extend(qs),
                s => s.kids().into_iter().for_each(|k| walk(k, out)),
            }
        }
        walk(self, &mut out);
        out
    }

    /// Whether this span nests more than `limit` levels (its slots' queries included), found
    /// without recursing past them.
    pub(crate) fn deeper_than(&self, limit: usize) -> bool {
        match self {
            _ if limit == 0 => true,
            Span::Slot(q) => q.deeper_than(limit - 1),
            Span::AllAt(qs) => qs.iter().any(|q| q.deeper_than(limit - 1)),
            s => s.kids().into_iter().any(|k| k.deeper_than(limit - 1)),
        }
    }

    /// Moves this node's child spans to `spans` and its queries to `queries`, so a tree too deep
    /// to drop by recursion is dropped a node at a time.
    pub(crate) fn take_apart(self, spans: &mut Vec<Span>, queries: &mut Vec<Query>) {
        match self {
            Span::Slot(q) => queries.push(q),
            Span::AllAt(qs) => queries.extend(qs),
            Span::Whole | Span::Empty => {}
            Span::Or(ks) | Span::Ordered(ks) | Span::Unordered(ks) => spans.extend(ks),
            Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => spans.push(*inner),
            Span::Containing(a, b) | Span::ContainedBy(a, b) | Span::NotContaining(a, b) | Span::NotContainedBy(a, b) | Span::Overlapping(a, b) | Span::NonOverlapping(a, b) | Span::Before(a, b) | Span::After(a, b) => spans.extend([*a, *b]),
        }
    }

    /// How many nodes this span holds, itself and its slots' `AllAt` members included.
    pub(crate) fn nodes(&self) -> usize {
        match self {
            Span::AllAt(qs) => 1 + qs.len(),
            s => 1 + s.kids().into_iter().map(Span::nodes).sum::<usize>(),
        }
    }

    /// The children of this node, in order.
    pub(crate) fn kids(&self) -> Vec<&Span> {
        match self {
            Span::Slot(_) | Span::AllAt(_) | Span::Whole | Span::Empty => vec![],
            Span::Or(ks) | Span::Ordered(ks) | Span::Unordered(ks) => ks.iter().collect(),
            Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => vec![inner],
            Span::Containing(a, b) | Span::ContainedBy(a, b) | Span::NotContaining(a, b) | Span::NotContainedBy(a, b) | Span::Overlapping(a, b) | Span::NonOverlapping(a, b) | Span::Before(a, b) | Span::After(a, b) => vec![a, b],
        }
    }
}

impl Prog {
    /// The most heap this program's evaluation holds (`run`, `intervals`): bytes per distinct
    /// position of the row, and bytes whatever the row. Each node's list is an antichain, at most
    /// one interval per distinct start; building it, an OR holds its kids' lists together and a
    /// disjoint form its orders' (each an antichain) before they are minimized, an unordered node
    /// an event per kid's interval, an ordered one a cursor per kid. Lists grow by doubling (three
    /// times their items while they move) and are kept for reuse (`Scratch`): summed over nodes.
    /// Saturating, as the heap bound is.
    pub(crate) fn heap(&self) -> (u64, u64) {
        use std::num::Saturating as S;
        let (iv, n) = (S(std::mem::size_of::<Iv>() as u64), |k: usize| S(k as u64));
        let per_position = self.nodes.iter().map(|node| match node {
            N::Or(ks) => S(3) * iv * n(ks.len()),
            N::Disjoint(os) => S(3) * iv * (n(os.len()) + S(1)),
            N::Unordered(gs) => S(3) * iv + S(3 * 16) * n(gs.len()),
            _ => S(3) * iv,
        });
        let fixed = self.nodes.iter().map(|node| match node {
            N::Ordered(ks) | N::Or(ks) | N::AllAt(ks) => S(64) + S(40) * n(ks.len()),
            N::Disjoint(os) => S(64) + os.iter().map(|o| S(40) * n(o.len()) + S(24)).fold(S(0), |a, b| a + b),
            N::Unordered(gs) => S(64) + S(48) * n(gs.len()),
            _ => S(64),
        });
        (per_position.fold(S(0), |a, b| a + b).0, (fixed.fold(S(0), |a, b| a + b) + S(24) * n(self.nodes.len())).0)
    }

    fn push(&mut self, n: N) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// `gap_read`: read by a gap filter (directly, or through `Or`s), so an `Unordered` takes its
    /// disjoint form.
    fn add(&mut self, s: &Span, gap_read: bool, slot: &mut dyn FnMut(&Query, &mut Prog) -> usize) -> io::Result<usize> {
        let mut kids = |p: &mut Prog, ks: &[Span], gap_read: bool| ks.iter().map(|k| p.add(k, gap_read, slot)).collect::<io::Result<Vec<usize>>>();
        let n = match s {
            Span::Slot(q) => N::Slot(slot(q, self)),
            Span::AllAt(qs) => N::AllAt(qs.iter().map(|q| slot(q, self)).collect()),
            Span::Whole => N::Whole,
            Span::Empty => N::Empty,
            Span::Or(ks) => N::Or(kids(self, ks, gap_read)?),
            Span::Ordered(ks) => N::Ordered(kids(self, ks, false)?),
            Span::Unordered(ks) if gap_read => {
                if ks.len() > MAX_DISJOINT {
                    return Err(crate::refuse("query-too-many-patterns", format!("an unordered span under a gap filter may have {MAX_DISJOINT} parts, not {}", ks.len())));
                }
                let ids = kids(self, ks, false)?;
                let group = groups(ks);
                let mut orders: Vec<Vec<usize>> = Vec::new();
                let mut seen = std::collections::HashSet::new();
                permute(&mut (0..ks.len()).collect(), 0, &mut |order| {
                    if seen.insert(order.iter().map(|&i| group[i]).collect::<Vec<_>>()) {
                        orders.push(order.iter().map(|&i| ids[i]).collect());
                    }
                });
                self.disjoint += orders.len() * ks.len();
                if self.disjoint > MAX_DISJOINT_PARTS {
                    return Err(crate::refuse("query-too-many-patterns", format!("a span's unordered parts under gap filters may take {MAX_DISJOINT_PARTS} parts in all in their disjoint forms")));
                }
                N::Disjoint(orders)
            }
            Span::Unordered(ks) => {
                let ids = kids(self, ks, false)?;
                // (first child of the group, how many children share it), in order
                let mut out: Vec<(usize, usize)> = Vec::new();
                let mut at: Vec<Option<usize>> = vec![None; ks.len()]; // a group's place in `out`
                for (i, g) in groups(ks).into_iter().enumerate() {
                    match at[g] {
                        Some(k) => out[k].1 += 1,
                        None => {
                            at[g] = Some(out.len());
                            out.push((ids[i], 1));
                        }
                    }
                }
                N::Unordered(out)
            }
            Span::Gaps { lo, hi, inner } => N::Gaps(*lo, *hi, self.add(inner, true, slot)?),
            Span::MaxWidth(w, inner) => N::MaxWidth(*w, self.add(inner, false, slot)?),
            Span::Window(f, inner) => N::Window(*f, self.add(inner, false, slot)?),
            Span::Containing(a, b) => self.rel(Rel::Containing, a, b, slot)?,
            Span::ContainedBy(a, b) => self.rel(Rel::ContainedBy, a, b, slot)?,
            Span::NotContaining(a, b) => self.rel(Rel::NotContaining, a, b, slot)?,
            Span::NotContainedBy(a, b) => self.rel(Rel::NotContainedBy, a, b, slot)?,
            Span::Overlapping(a, b) => self.rel(Rel::Overlapping, a, b, slot)?,
            Span::NonOverlapping(a, b) => self.rel(Rel::NonOverlapping, a, b, slot)?,
            Span::Before(a, b) => self.rel(Rel::Before, a, b, slot)?,
            Span::After(a, b) => self.rel(Rel::After, a, b, slot)?,
        };
        Ok(self.push(n))
    }

    fn rel(&mut self, r: Rel, a: &Span, b: &Span, slot: &mut dyn FnMut(&Query, &mut Prog) -> usize) -> io::Result<N> {
        Ok(N::Rel(r, self.add(a, false, slot)?, self.add(b, false, slot)?))
    }

    /// Whether the span holds in a row whose slots stand at `pos(slot)` (ascending, no repeats),
    /// with `len` terms and position extent `extent` in the field.
    pub(crate) fn eval<'p>(&self, s: &mut Scratch, pos: &'p dyn Fn(usize) -> &'p [u32], len: u32, extent: u32) -> bool {
        let v = self.run(self.root, s, &Row { pos, len, extent });
        let hit = !v.is_empty();
        s.give(v);
        hit
    }

    /// The span's intervals in the row, ascending: what it matched (for highlights).
    #[allow(dead_code)] // piece 4's highlights
    pub(crate) fn intervals<'p>(&self, s: &mut Scratch, pos: &'p dyn Fn(usize) -> &'p [u32], len: u32, extent: u32, out: &mut Vec<(u32, u32)>) {
        let v = self.run(self.root, s, &Row { pos, len, extent });
        out.clear();
        out.extend(v.iter().map(|iv| (iv.0, iv.1)));
        s.give(v);
    }

    /// Node `n`'s antichain in the row, ascending, each interval with its gap count.
    fn run(&self, n: usize, s: &mut Scratch, row: &Row) -> Vec<Iv> {
        let mut out = s.take();
        match &self.nodes[n] {
            N::Slot(k) => out.extend((row.pos)(*k).iter().map(|&p| (p, p, 0))),
            N::AllAt(ks) => {
                if let Some((first, rest)) = ks.split_first() {
                    out.extend((row.pos)(*first).iter().filter(|p| rest.iter().all(|k| (row.pos)(*k).binary_search(p).is_ok())).map(|&p| (p, p, 0)));
                }
            }
            N::Whole => {
                if row.len > 0 {
                    out.push((0, row.extent.max(row.len) - 1, 0));
                }
            }
            N::Empty => {}
            N::Or(ks) => {
                for &k in ks {
                    let v = self.run(k, s, row);
                    out.extend_from_slice(&v);
                    s.give(v);
                }
                minimize(&mut out);
            }
            N::Ordered(ks) => {
                let vs: Vec<Vec<Iv>> = ks.iter().map(|&k| self.run(k, s, row)).collect();
                ordered(&vs, &mut out);
                vs.into_iter().for_each(|v| s.give(v));
            }
            N::Disjoint(orders) => {
                // each distinct child evaluated once
                let mut ids: Vec<usize> = orders.iter().flatten().copied().collect();
                ids.sort_unstable();
                ids.dedup();
                let vs: Vec<Vec<Iv>> = ids.iter().map(|&k| self.run(k, s, row)).collect();
                let mut chain: Vec<&[Iv]> = Vec::new();
                let mut part = s.take();
                for order in orders {
                    chain.clear();
                    chain.extend(order.iter().map(|k| vs[ids.binary_search(k).expect("evaluated")].as_slice()));
                    part.clear();
                    ordered(&chain, &mut part);
                    out.extend_from_slice(&part);
                }
                s.give(part);
                vs.into_iter().for_each(|v| s.give(v));
                minimize(&mut out);
            }
            N::Unordered(groups) => {
                let vs: Vec<(Vec<Iv>, usize)> = groups.iter().map(|&(k, m)| (self.run(k, s, row), m)).collect();
                unordered(&vs, &mut out);
                vs.into_iter().for_each(|v| s.give(v.0));
            }
            N::Gaps(lo, hi, k) => {
                let v = self.run(*k, s, row);
                out.extend(v.iter().filter(|iv| (*lo..=*hi).contains(&iv.2)));
                s.give(v);
            }
            N::MaxWidth(w, k) => {
                let v = self.run(*k, s, row);
                out.extend(v.iter().filter(|iv| (iv.1 - iv.0) < *w).map(|iv| (iv.0, iv.1, 0)));
                s.give(v);
            }
            N::Window(f, k) => {
                if let Some((lo, hi)) = f.window(row.len) {
                    let v = self.run(*k, s, row);
                    out.extend(v.iter().filter(|iv| lo <= iv.0 && iv.1 <= hi).map(|iv| (iv.0, iv.1, 0)));
                    s.give(v);
                }
            }
            N::Rel(r, a, b) => {
                let va = self.run(*a, s, row);
                if !va.is_empty() {
                    let vb = self.run(*b, s, row);
                    out.extend(va.iter().filter(|x| relates(*r, x, &vb)).map(|x| (x.0, x.1, 0)));
                    s.give(vb);
                }
                s.give(va);
            }
        }
        out
    }
}

/// Calls `f` with every order of `xs[at..]` after `xs[..at]`.
fn permute(xs: &mut Vec<usize>, at: usize, f: &mut dyn FnMut(&[usize])) {
    if at == xs.len() {
        return f(xs);
    }
    for i in at..xs.len() {
        xs.swap(at, i);
        permute(xs, at + 1, f);
        xs.swap(at, i);
    }
}

/// An interval and its gap count.
type Iv = (u32, u32, u32);

struct Row<'a> {
    pos: &'a dyn Fn(usize) -> &'a [u32],
    len: u32,
    extent: u32,
}

/// Interval buffers kept across rows, so evaluation allocates nothing once warm.
#[derive(Default)]
pub(crate) struct Scratch(Vec<Vec<Iv>>);

impl Scratch {
    fn take(&mut self) -> Vec<Iv> {
        let mut v = self.0.pop().unwrap_or_default();
        v.clear();
        v
    }

    fn give(&mut self, v: Vec<Iv>) {
        self.0.push(v);
    }
}

/// Keeps the minimal intervals, ascending; among equal ones, the smallest gap count.
fn minimize(v: &mut Vec<Iv>) {
    v.sort_unstable_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)).then(a.2.cmp(&b.2)));
    let mut last: Option<u32> = None; // the greatest start kept
    v.retain(|iv| {
        let keep = last.is_none_or(|s| iv.0 > s);
        if keep {
            last = Some(iv.0);
        }
        keep
    });
}

/// `Ordered` over the children's antichains: the minimal intervals of chains whose parts each end
/// before the next starts, each with the gap count of the chain that reports it.
fn ordered<V: AsRef<[Iv]>>(vs: &[V], out: &mut Vec<Iv>) {
    if vs.is_empty() || vs.iter().any(|v| v.as_ref().is_empty()) {
        return;
    }
    let first = vs[0].as_ref();
    if vs.len() == 1 {
        out.extend(first.iter().map(|iv| (iv.0, iv.1, 0)));
        return;
    }
    // for each first part, the earliest-ending chain (each later part the first starting after);
    // once a part is the one the previous chain chose, the rest of the chain is the same, so
    // the pointers' moves bound the work: linear in the parts
    let (mut at, mut prev, mut prev_end) = (vec![0usize; vs.len()], vec![usize::MAX; vs.len()], 0);
    'outer: for x in first {
        let mut end = x.1;
        for (c, v) in vs.iter().enumerate().skip(1) {
            let v = v.as_ref();
            while at[c] < v.len() && v[at[c]].0 <= end {
                at[c] += 1;
            }
            if at[c] == v.len() {
                break 'outer; // later first parts end later still: none completes
            }
            if at[c] == prev[c] {
                end = prev_end;
                break;
            }
            prev[c] = at[c];
            end = v[at[c]].1;
        }
        prev_end = end;
        out.push((x.0, end, 0));
    }
    minimize(out);
    // the reporting chain, from the end: the part ending at `e`, then each earlier child's latest
    // part ending before the chosen one starts
    for iv in out.iter_mut() {
        let last = vs[vs.len() - 1].as_ref();
        let k = last.partition_point(|p| p.1 < iv.1);
        let (mut start, mut widths) = (last[k].0, (last[k].1 - last[k].0) as u64 + 1);
        for v in vs[..vs.len() - 1].iter().rev() {
            let v = v.as_ref();
            let k = v.partition_point(|p| p.1 < start) - 1;
            start = v[k].0;
            widths += (v[k].1 - v[k].0) as u64 + 1;
        }
        iv.2 = ((iv.1 - iv.0) as u64 + 1 - widths) as u32;
    }
}

/// `Unordered` over groups of structurally equal children (an antichain and how many children
/// share it): one interval per child, distinct within a group, overlapping across groups.
fn unordered(groups: &[(Vec<Iv>, usize)], out: &mut Vec<Iv>) {
    if groups.is_empty() || groups.iter().any(|(v, m)| v.len() < *m) {
        return;
    }
    // every interval's start, with its group, ascending
    let mut events: Vec<(u32, usize)> = groups.iter().enumerate().flat_map(|(g, (v, _))| v.iter().map(move |iv| (iv.0, g))).collect();
    events.sort_unstable();
    // For each start s, every group's first m intervals starting at or after s: the tightest
    // choice whose leftmost part starts at s (some group has an interval there). Each group's
    // m-th end only grows with s, so the largest of them is kept as a running maximum, and only
    // the groups whose intervals s passes move: linear after the sort.
    let mut at = vec![0usize; groups.len()];
    let mut hi = groups.iter().map(|(v, m)| v[m - 1].1).max().expect("a group");
    let mut passed = 0; // events starting before the start at hand
    let mut k = 0;
    while k < events.len() {
        let s = events[k].0;
        while passed < events.len() && events[passed].0 < s {
            let g = events[passed].1;
            let (v, m) = &groups[g];
            at[g] += 1;
            if at[g] + m > v.len() {
                minimize(out);
                return; // this group can't supply m parts from here on
            }
            hi = hi.max(v[at[g] + m - 1].1);
            passed += 1;
        }
        out.push((s, hi, 0));
        while k < events.len() && events[k].0 == s {
            k += 1;
        }
    }
    minimize(out);
}

/// Whether interval `a` relates to some (or, negated, no) interval of antichain `b` as `r` asks.
fn relates(r: Rel, a: &Iv, b: &[Iv]) -> bool {
    // b ascends by start and by end
    let any = match r {
        Rel::Containing | Rel::NotContaining => {
            let k = b.partition_point(|x| x.0 < a.0);
            b.get(k).is_some_and(|x| x.1 <= a.1)
        }
        Rel::ContainedBy | Rel::NotContainedBy => {
            let k = b.partition_point(|x| x.0 <= a.0);
            k > 0 && b[k - 1].1 >= a.1
        }
        Rel::Overlapping | Rel::NonOverlapping => {
            let k = b.partition_point(|x| x.0 <= a.1);
            k > 0 && b[k - 1].1 >= a.0
        }
        Rel::Before => b.last().is_some_and(|x| x.0 > a.0),
        Rel::After => b.first().is_some_and(|x| x.0 < a.0),
    };
    match r {
        Rel::NotContaining | Rel::NotContainedBy | Rel::NonOverlapping => !any,
        _ => any,
    }
}

/// The intervals of `p` in a row, by enumerating every witness the spec's table names (every
/// chain, every choice), then the minimal ones, then the reporting chain's gap count. Shares no
/// algorithm with `Prog::eval`.
#[cfg(test)]
pub(crate) fn brute<'p>(p: &Prog, pos: &'p dyn Fn(usize) -> &'p [u32], len: u32, extent: u32) -> Vec<(u32, u32)> {
    brute_node(p, p.root, pos, len, extent).into_iter().map(|(s, e, _)| (s, e)).collect()
}

#[cfg(test)]
fn brute_node<'p>(p: &Prog, n: usize, pos: &'p dyn Fn(usize) -> &'p [u32], len: u32, extent: u32) -> Vec<Iv> {
    use std::collections::BTreeMap;
    let run = |k: usize| brute_node(p, k, pos, len, extent);
    // the minimal witnesses, smallest gap count among equal intervals, by pairwise comparison
    let minimal = |w: Vec<Iv>| -> Vec<Iv> {
        let mut best: BTreeMap<(u32, u32), u32> = BTreeMap::new();
        for (s, e, g) in w {
            let b = best.entry((s, e)).or_insert(g);
            *b = (*b).min(g);
        }
        let all: Vec<(u32, u32)> = best.keys().copied().collect();
        let mut out: Vec<Iv> = best.into_iter().filter(|((s, e), _)| !all.iter().any(|&(s2, e2)| (s2, e2) != (*s, *e) && s2 >= *s && e2 <= *e)).map(|((s, e), g)| (s, e, g)).collect();
        out.sort();
        out
    };
    // every chain of one part per antichain, each part ending before the next starts
    fn chains(vs: &[Vec<Iv>]) -> Vec<Vec<Iv>> {
        let mut all: Vec<Vec<Iv>> = vec![vec![]];
        for v in vs {
            let mut next = Vec::new();
            for c in &all {
                for x in v.iter().filter(|x| c.last().is_none_or(|l| l.1 < x.0)) {
                    next.push([c.clone(), vec![*x]].concat());
                }
            }
            all = next;
        }
        all
    }
    let ordered = |vs: Vec<Vec<Iv>>| -> Vec<Iv> {
        let cs = chains(&vs);
        let ends = minimal(cs.iter().map(|c| (c[0].0, c[c.len() - 1].1, 0)).collect());
        ends.into_iter()
            .map(|(s, e, _)| {
                // the reporting chain: among chains spanning exactly [s, e], the one whose parts
                // start latest, compared from the last part back
                let c = cs.iter().filter(|c| c[0].0 == s && c[c.len() - 1].1 == e).max_by_key(|c| c.iter().rev().map(|x| x.0).collect::<Vec<u32>>()).expect("a chain spans it");
                let widths: u32 = c.iter().map(|x| x.1 - x.0 + 1).sum();
                (s, e, e - s + 1 - widths)
            })
            .collect()
    };
    match &p.nodes[n] {
        N::Slot(k) => pos(*k).iter().map(|&q| (q, q, 0)).collect(),
        N::AllAt(ks) if ks.is_empty() => vec![], // holds no term: no position
        N::AllAt(ks) => (0..extent.max(len) + 1).filter(|q| ks.iter().all(|k| pos(*k).contains(q))).map(|q| (q, q, 0)).collect(),
        N::Whole => if len > 0 { vec![(0, extent.max(len) - 1, 0)] } else { vec![] },
        N::Empty => vec![],
        N::Or(ks) => minimal(ks.iter().flat_map(|&k| run(k)).collect()),
        N::Ordered(ks) => ordered(ks.iter().map(|&k| run(k)).collect()),
        N::Disjoint(orders) => minimal(orders.iter().flat_map(|o| ordered(o.iter().map(|&k| run(k)).collect())).collect()),
        N::Unordered(groups) => {
            // expand groups back into children; a choice picks one interval index per child,
            // distinct among the children of one group
            let kids: Vec<(usize, Vec<Iv>)> = groups.iter().enumerate().flat_map(|(g, (k, m))| std::iter::repeat_n((g, run(*k)), *m)).collect();
            let mut choices: Vec<Vec<(usize, usize)>> = vec![vec![]]; // (group, index)
            for (g, v) in &kids {
                let mut next = Vec::new();
                for c in &choices {
                    for i in (0..v.len()).filter(|i| !c.contains(&(*g, *i))) {
                        next.push([c.clone(), vec![(*g, i)]].concat());
                    }
                }
                choices = next;
            }
            if kids.is_empty() {
                return vec![];
            }
            minimal(choices.iter().map(|c| {
                let ivs: Vec<Iv> = c.iter().enumerate().map(|(i, &(_, x))| kids[i].1[x]).collect();
                (ivs.iter().map(|x| x.0).min().expect("a child"), ivs.iter().map(|x| x.1).max().expect("a child"), 0)
            }).collect())
        }
        N::Gaps(lo, hi, k) => run(*k).into_iter().filter(|x| *lo <= x.2 && x.2 <= *hi).collect(),
        N::MaxWidth(w, k) => run(*k).into_iter().filter(|x| ((x.1 - x.0) as u64) < *w as u64).map(|x| (x.0, x.1, 0)).collect(),
        N::Window(f, k) => match f.window(len) {
            None => vec![],
            Some((lo, hi)) => run(*k).into_iter().filter(|x| lo <= x.0 && x.1 <= hi).map(|x| (x.0, x.1, 0)).collect(),
        },
        N::Rel(r, a, b) => {
            let vb = run(*b);
            let test = |x: &Iv| match r {
                Rel::Containing | Rel::NotContaining => vb.iter().any(|y| x.0 <= y.0 && y.1 <= x.1),
                Rel::ContainedBy | Rel::NotContainedBy => vb.iter().any(|y| y.0 <= x.0 && x.1 <= y.1),
                Rel::Overlapping | Rel::NonOverlapping => vb.iter().any(|y| x.0 <= y.1 && y.0 <= x.1),
                Rel::Before => vb.iter().any(|y| y.0 > x.0),
                Rel::After => vb.iter().any(|y| y.0 < x.0),
            };
            let neg = matches!(r, Rel::NotContaining | Rel::NotContainedBy | Rel::NonOverlapping);
            run(*a).into_iter().filter(|x| test(x) != neg).map(|x| (x.0, x.1, 0)).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Span::*;

    fn t(s: &str) -> Span {
        Slot(Query::Term(s.into()))
    }
    fn b(s: Span) -> Box<Span> {
        Box::new(s)
    }
    fn gaps(lo: u32, hi: u32, s: Span) -> Span {
        Gaps { lo, hi, inner: b(s) }
    }

    /// The span's intervals in a row of whitespace-separated words (`_` an empty position),
    /// by `eval` and by `brute`, which must agree.
    fn on(s: &Span, row: &str) -> Vec<(u32, u32)> {
        let words: Vec<&str> = row.split(' ').collect();
        let mut names: Vec<String> = Vec::new();
        let p = s
            .compile(&mut |q| {
                let Query::Term(t) = q else { panic!("terms only") };
                names.iter().position(|n| n == t).unwrap_or_else(|| {
                    names.push(t.clone());
                    names.len() - 1
                })
            })
            .unwrap();
        let lists: Vec<Vec<u32>> = names.iter().map(|n| words.iter().enumerate().filter(|(_, w)| *w == n).map(|(i, _)| i as u32).collect()).collect();
        let len = words.iter().filter(|w| **w != "_").count() as u32;
        let pos = |k: usize| lists[k].as_slice();
        let mut got = Vec::new();
        p.intervals(&mut Scratch::default(), &pos, len, words.len() as u32, &mut got);
        assert_eq!(got, brute(&p, &pos, len, words.len() as u32), "{s:?} on {row}");
        assert_eq!(p.eval(&mut Scratch::default(), &pos, len, words.len() as u32), !got.is_empty());
        got
    }

    #[test]
    fn table_examples() {
        // typed: a dependency's PartialEq impls (tantivy-stemmers' precis-core) make a bare [] ambiguous
        let none: [(u32, u32); 0] = [];
        // "t1 _ t3" on t1 t1 t3: Ordered's only minimal interval is [1, 2], with no gap
        assert_eq!(on(&gaps(1, 1, Ordered(vec![t("t1"), t("t3")])), "t1 t1 t3"), none);
        assert_eq!(on(&gaps(1, 1, Ordered(vec![t("t1"), t("t3")])), "t1 x t3"), [(0, 2)]);
        // t1 NEAR/0 [t1 t2] on t1 t2: the disjoint form
        assert_eq!(on(&gaps(0, 0, Unordered(vec![t("t1"), Or(vec![t("t1"), t("t2")])])), "t1 t2"), [(0, 1)]);
        assert_eq!(on(&gaps(0, 0, Unordered(vec![t("a"), t("b")])), "b a"), [(0, 1)]);
        // "a _ b __ c", left-nested
        let s = gaps(2, 2, Ordered(vec![gaps(1, 1, Ordered(vec![t("a"), t("b")])), t("c")]));
        assert_eq!(on(&s, "a x b x x c"), [(0, 5)]);
        assert_eq!(on(&s, "a x b x c"), none);
        // "a _ b"~1: one shared budget with a floor
        let s = gaps(1, 2, Ordered(vec![t("a"), t("b")]));
        assert_eq!(on(&s, "a b"), none);
        assert_eq!(on(&s, "a x x b"), [(0, 3)]);
        assert_eq!(on(&s, "a x x x b"), none);
        // Unordered may overlap; structurally equal children take distinct intervals
        assert_eq!(on(&Unordered(vec![t("a"), Or(vec![t("a"), t("b")])]), "a"), [(0, 0)]);
        assert_eq!(on(&Unordered(vec![t("a"), t("a")]), "a"), none);
        assert_eq!(on(&Unordered(vec![t("a"), t("a")]), "a x a"), [(0, 2)]);
        // relations
        let ab = || gaps(0, 5, Unordered(vec![t("a"), t("b")]));
        assert_eq!(on(&Containing(b(ab()), b(t("c"))), "a c b"), [(0, 2)]);
        assert_eq!(on(&NotContaining(b(ab()), b(t("c"))), "a c b"), none);
        assert_eq!(on(&ContainedBy(b(t("c")), b(ab())), "a c b c"), [(1, 1)]);
        assert_eq!(on(&NotContainedBy(b(t("c")), b(ab())), "a c b c"), [(3, 3)]);
        assert_eq!(on(&Overlapping(b(ab()), b(gaps(0, 5, Unordered(vec![t("c"), t("d")])))), "a c b d"), [(0, 2)]);
        assert_eq!(on(&NonOverlapping(b(t("a")), b(t("b"))), "a b"), [(0, 0)]);
        assert_eq!(on(&Before(b(t("a")), b(t("b"))), "a b"), [(0, 0)]);
        assert_eq!(on(&Before(b(t("a")), b(t("b"))), "b a"), none);
        assert_eq!(on(&After(b(t("a")), b(t("b"))), "b a"), [(1, 1)]);
        assert_eq!(on(&Before(b(t("a")), b(t("a"))), "a"), none);
        // `*` covers the extent, gaps included
        assert_eq!(on(&NotContaining(b(Whole), b(t("z"))), "a _ _ b"), [(0, 3)]);
        assert_eq!(on(&NotContaining(b(Whole), b(t("a"))), "a _ _ b"), none);
        assert_eq!(on(&MaxWidth(3, b(ab())), "a x b"), [(0, 2)]);
        assert_eq!(on(&MaxWidth(2, b(ab())), "a x b"), none);
        assert_eq!(on(&Window(PosFilter::FirstWords(2), b(t("a"))), "x a a"), [(1, 1)]);
        assert_eq!(on(&Window(PosFilter::LastWords(1), b(t("a"))), "x a a"), [(2, 2)]);
        assert_eq!(on(&AllAt(vec![Query::Term("a".into())]), "a"), [(0, 0)]);
        assert_eq!(on(&Empty, "a"), none);
    }

    /// Rows holding every child's term: the work grows with the positions, not their product
    /// with the children.
    #[test]
    fn wide_spans_are_linear() {
        let k = 10_000;
        let names: Vec<String> = (0..k).map(|i| format!("w{i}")).collect();
        // Unordered of 10,000 children over a row of 100,000 positions
        let span = Unordered(names.iter().map(|n| t(n)).collect());
        let p = span.compile(&mut |q| match q {
            Query::Term(n) => n[1..].parse().unwrap(),
            _ => unreachable!(),
        }).unwrap();
        let lists: Vec<Vec<u32>> = (0..k).map(|i| (0..10).map(|r| (r * k + i) as u32).collect()).collect();
        let t0 = std::time::Instant::now();
        assert!(p.eval(&mut Scratch::default(), &|s| lists[s].as_slice(), (10 * k) as u32, (10 * k) as u32));
        // Ordered of 5,001 parts: 50,000 `a`s, then w1..w5000
        let words: Vec<Span> = std::iter::once(t("a")).chain((1..=5000).map(|i| t(&format!("w{i}")))).collect();
        let p = Ordered(words).compile(&mut |q| match q {
            Query::Term(n) if n == "a" => 0,
            Query::Term(n) => n[1..].parse().unwrap(),
            _ => unreachable!(),
        }).unwrap();
        let mut lists = vec![(0..50_000).collect::<Vec<u32>>()];
        lists.extend((1..=5000u32).map(|i| vec![50_000 + i - 1]));
        assert!(p.eval(&mut Scratch::default(), &|s| lists[s].as_slice(), 55_000, 55_000));
        assert!(t0.elapsed().as_secs_f64() < 1.0, "{:?}", t0.elapsed());
    }

    /// A child that a wrap made equal to a third, different child is wrapped again.
    #[test]
    fn keep_groups_never_merges() {
        let pre = |p: &str| Slot(Query::Prefix(p.into()));
        let abc = || Slot(Query::Or(vec![Query::Term("abc".into())]));
        let before = vec![pre("a"), pre("ab"), Or(vec![pre("a")])];
        let mut after = vec![abc(), abc(), Or(vec![abc()])];
        keep_groups(&before, &mut after).unwrap();
        assert_eq!(groups(&after), [0, 1, 2]);
        let before = vec![pre("a"), pre("a"), pre("ab")];
        let mut after = vec![abc(), abc(), abc()];
        keep_groups(&before, &mut after).unwrap();
        assert_eq!(groups(&after), [0, 0, 2]);
    }

    /// Children that collide after expansion, at random: the regrouped span (the index's) has the
    /// intervals the span as written has (the matcher's), by `brute`.
    #[test]
    fn regrouped_equals_written() {
        let pre = |p: &str| Slot(Query::Prefix(p.into()));
        let menu = [pre("a"), pre("ab"), Or(vec![pre("a")]), Or(vec![pre("ab")]), Or(vec![Or(vec![pre("a")])])];
        let abc = || Slot(Query::Or(vec![Query::Term("abc".into())]));
        let expand = |s: &Span| -> Span {
            let mut s = s.clone();
            fn walk(s: &mut Span, to: &dyn Fn() -> Span) {
                match s {
                    Slot(_) => *s = to(),
                    Or(ks) => ks.iter_mut().for_each(|k| walk(k, to)),
                    _ => unreachable!(),
                }
            }
            walk(&mut s, &abc);
            s
        };
        let mut r = Rng(0xC0FFEE);
        for _ in 0..2_000 {
            let before: Vec<Span> = (0..1 + r.next(5)).map(|_| menu[r.next(5) as usize].clone()).collect();
            let mut after: Vec<Span> = before.iter().map(expand).collect();
            keep_groups(&before, &mut after).unwrap();
            let written = Unordered(before.clone()).compile(&mut |_| 0).unwrap();
            let regrouped = Unordered(after).compile(&mut |_| 0).unwrap();
            let positions: Vec<u32> = (0..8).filter(|_| r.next(2) == 0).collect();
            let pos = |_: usize| positions.as_slice();
            let mut got = Vec::new();
            regrouped.intervals(&mut Scratch::default(), &pos, positions.len() as u32, 8, &mut got);
            assert_eq!(got, brute(&written, &pos, positions.len() as u32, 8), "{before:?} {positions:?}");
        }
    }

    #[test]
    fn window_arithmetic_saturates() {
        use PosFilter::*;
        let max = u32::MAX;
        for len in [0, 1, 7, 50_000_000, max] {
            for p in [0, 1, 25, 50, 100, 101, max] {
                let c = |len: u32| ((len as u64 * p.min(100) as u64).min(max as u64)).div_ceil(100) as u32;
                assert_eq!(FirstPct(p).window(len), c(len).checked_sub(1).map(|e| (0, e)), "{len} {p}");
                let x = ((len as u64 * (100 - p.min(100)) as u64).min(max as u64)).div_ceil(200);
                let want = (len as u64 >= 2 * x + 1).then(|| (x as u32, (len as u64 - x - 1) as u32));
                assert_eq!(MiddlePct(p).window(len), want, "{len} {p}");
                let last = c(len).min(len);
                assert_eq!(LastPct(p).window(len), (last > 0).then(|| (len - last, len - 1)), "{len} {p}");
            }
            for n in [0, 1, 3, max] {
                assert_eq!(FirstWords(n).window(len), (n > 0).then(|| (0, n - 1)));
                assert_eq!(LastWords(n).window(len), (n > 0 && len > 0).then(|| (len - n.min(len), len - 1)));
                assert_eq!(Words(1, n).window(len), FirstWords(n).window(len));
            }
            assert_eq!(Words(3, 2).window(len), None);
            assert_eq!(Words(0, 0).window(len), None);
            assert_eq!(Words(0, 4).window(len), Some((0, 3)));
        }
        assert_eq!(FirstPct(100).window(50_000_000), Some((0, 42_949_672)));
    }

    /// A small deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }
    }

    fn random_span(r: &mut Rng, depth: u32) -> Span {
        let term = |r: &mut Rng| Query::Term(["a", "b", "c", "d"][r.next(4) as usize].into());
        let leaf = depth == 0 || r.next(4) == 0;
        if leaf {
            return match r.next(12) {
                0 => AllAt(vec![term(r), term(r)]),
                1 => Whole,
                2 => Empty,
                _ => Slot(term(r)),
            };
        }
        let kids = |r: &mut Rng| (0..1 + r.next(3)).map(|_| random_span(r, depth - 1)).collect::<Vec<_>>();
        let one = |r: &mut Rng| b(random_span(r, depth - 1));
        let filter = |r: &mut Rng| {
            let n = r.next(6) as u32;
            match r.next(6) {
                0 => PosFilter::FirstWords(n),
                1 => PosFilter::FirstPct(n * 20),
                2 => PosFilter::LastWords(n),
                3 => PosFilter::LastPct(n * 20),
                4 => PosFilter::MiddlePct(n * 20),
                _ => PosFilter::Words(r.next(5) as u32, r.next(8) as u32),
            }
        };
        match r.next(14) {
            0 => Or(kids(r)),
            1 => Ordered(kids(r)),
            2 => Unordered(kids(r)),
            3 | 4 => {
                let lo = r.next(3) as u32;
                let inner = match r.next(3) {
                    0 => Ordered(kids(r)),
                    1 => Unordered(kids(r)),
                    _ => Or(vec![Unordered(kids(r)), random_span(r, depth - 1)]),
                };
                gaps(lo, lo + r.next(3) as u32, inner)
            }
            5 => MaxWidth(r.next(6) as u32, one(r)),
            6 => Window(filter(r), one(r)),
            7 => Containing(one(r), one(r)),
            8 => ContainedBy(one(r), one(r)),
            9 => NotContaining(one(r), one(r)),
            10 => NotContainedBy(one(r), one(r)),
            11 => Overlapping(one(r), one(r)),
            12 => NonOverlapping(one(r), one(r)),
            _ => match r.next(2) {
                0 => Before(one(r), one(r)),
                _ => After(one(r), one(r)),
            },
        }
    }

    #[test]
    fn eval_equals_brute() {
        let mut r = Rng(0x9E3779B97F4A7C15);
        let mut s = Scratch::default();
        let (mut hits, mut got) = (0, Vec::new());
        for i in 0..100_000 {
            let span = random_span(&mut r, 1 + (i % 5) as u32);
            let names = ["a", "b", "c", "d"];
            let p = span.compile(&mut |q| match q {
                Query::Term(t) => names.iter().position(|n| n == t).expect("a name"),
                _ => unreachable!(),
            });
            let Ok(p) = p else { continue };
            // a row: positions 0..extent, some empty, some holding two terms
            let extent = r.next(14) as u32;
            let mut lists = vec![Vec::new(); 4];
            let mut len = 0;
            for q in 0..extent {
                for _ in 0..[0, 1, 1, 1, 2][r.next(5) as usize] {
                    lists[r.next(4) as usize].push(q);
                    len += 1;
                }
            }
            lists.iter_mut().for_each(|l| l.dedup());
            let extent = extent + r.next(3) as u32;
            let pos = |k: usize| lists[k].as_slice();
            p.intervals(&mut s, &pos, len, extent, &mut got);
            assert_eq!(got, brute(&p, &pos, len, extent), "{span:?} {lists:?} len {len} extent {extent}");
            assert_eq!(p.eval(&mut s, &pos, len, extent), !got.is_empty());
            hits += !got.is_empty() as usize;
        }
        assert!(hits > 10_000, "only {hits} non-empty: a weak test");
    }
}
