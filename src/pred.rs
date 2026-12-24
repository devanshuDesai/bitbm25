//! Contract v2's predicate and ordering: the WHERE clause as far as the index can evaluate it,
//! three-valued, and the sort keys a scan supplies.

use std::io;

use crate::value::keyword;
use crate::{bad_input, Query, Value};

/// A predicate tree over one row space. Leaves (`==>` predicates) are the only scored nodes; a
/// row's score is the sum over the leaves it satisfies (dis-max: the max of its children).
/// Evaluated with SQL's three-valued logic; a row matches only if TRUE. Parts the host can't push
/// down are `True` here and stay heap quals.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Pred {
    /// `field ==> query`: UNKNOWN where the row's field is NULL.
    Leaf { field: u16, query: Query, weight: Weighting },
    Filter(Filter),
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
    DisMax(Vec<Pred>),
    True,
}

/// Most levels a `Pred` nests (its leaves' queries have their own limit, `Query::check`'s).
pub(crate) const MAX_PRED_DEPTH: usize = 256;

/// Whether `p` nests past the limits, its levels or a leaf's query's, found without recursing
/// past them.
pub(crate) fn too_deep(p: &Pred, limit: usize) -> bool {
    match p {
        _ if limit == 0 => true,
        Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().any(|p| too_deep(p, limit - 1)),
        Pred::Not(p) => too_deep(p, limit - 1),
        Pred::Leaf { query, .. } => query.deeper_than(crate::query::MAX_DEPTH),
        Pred::Filter(_) | Pred::True => false,
    }
}

/// Drops `p` a node at a time (see `Query::dispose`).
pub(crate) fn dispose(p: Pred) {
    let mut stack = vec![p];
    while let Some(p) = stack.pop() {
        match p {
            Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => stack.extend(ps),
            Pred::Not(p) => stack.push(*p),
            Pred::Leaf { query, .. } => query.dispose(),
            Pred::Filter(_) | Pred::True => {}
        }
    }
}

/// Today's search: one query on field 0, scored by BM25.
impl From<Query> for Pred {
    fn from(query: Query) -> Pred {
        Pred::Leaf { field: 0, query, weight: Weighting::Bm25 }
    }
}

/// How a leaf scores a row that satisfies it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Weighting {
    Bm25,
    /// This score, whatever the row holds.
    Constant(f32),
}

/// A filter on a covered column, with Postgres's semantics for its kind; a NULL value is UNKNOWN.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    Cmp { col: u16, op: CmpOp, value: Value<'static> },
    In { col: u16, values: Vec<Value<'static>> },
    /// Keyword starts with these bytes.
    Prefix { col: u16, prefix: Vec<u8> },
    IsNull(u16),
    RangeOp { col: u16, op: RangeOp, value: Value<'static> },
    /// `value op ALL(col)` mirrored, so `op` reads element-first: every element `e` has `e op
    /// value` (TRUE on `'{}'`, even for a NULL `value`).
    ArrayAll { col: u16, op: CmpOp, value: Value<'static> },
    /// `col @> c`, `col <@ c`, `col = c` with an array constant `c` (`None`: a NULL constant).
    /// Postgres's `array_contain_compare` and `array_eq`: a NULL element matches nothing, except
    /// that `=` holds NULL equal to NULL.
    ArrayOp { col: u16, op: ArrayOp, values: Option<Vec<Value<'static>>> },
    /// `lower(col) op value` (`upper(col)` when `upper`): UNKNOWN where the bound is NULL (an
    /// empty range, an infinite bound).
    RangeBound { col: u16, upper: bool, op: CmpOp, value: Value<'static> },
    /// `isempty(col)`, `lower_inf(col)`, `upper_inf(col)`.
    RangeTest { col: u16, test: RangeTest },
}

impl Filter {
    /// This filter with its keywords made by `keyword`: blocks and rows are compared with them. A
    /// prefix of no bytes is `>= ''`, TRUE for the same values.
    pub(crate) fn kept(self) -> Filter {
        fn one(v: Value<'static>) -> Value<'static> {
            match v {
                Value::Keyword(k) => Value::Keyword(keyword(k)),
                Value::Multi(vs) => Value::Multi(vs.into_owned().into_iter().map(one).collect()),
                v => v,
            }
        }
        let all = |vs: Vec<Value<'static>>| vs.into_iter().map(one).collect();
        match self {
            Filter::Prefix { col, prefix } if prefix.is_empty() => Filter::Cmp { col, op: CmpOp::Ge, value: Value::Keyword(keyword(prefix)) },
            Filter::Cmp { col, op, value } => Filter::Cmp { col, op, value: one(value) },
            Filter::In { col, values } => Filter::In { col, values: all(values) },
            Filter::RangeOp { col, op, value } => Filter::RangeOp { col, op, value: one(value) },
            Filter::ArrayAll { col, op, value } => Filter::ArrayAll { col, op, value: one(value) },
            Filter::ArrayOp { col, op, values } => Filter::ArrayOp { col, op, values: values.map(all) },
            f @ (Filter::Prefix { .. } | Filter::IsNull(_) | Filter::RangeBound { .. } | Filter::RangeTest { .. }) => f,
        }
    }
}

/// The array operators beside `&&` (which is `RangeOp::Overlaps` on an array column).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrayOp {
    Contains,
    ContainedBy,
    Equals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeTest {
    IsEmpty,
    LowerInf,
    UpperInf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    /// The orders of a value to the constant for which the comparison is TRUE, a bit each: 1 less,
    /// 2 equal, 4 greater.
    pub(crate) fn orders(self) -> u64 {
        match self {
            CmpOp::Eq => 2,
            CmpOp::Ne => 5,
            CmpOp::Lt => 1,
            CmpOp::Le => 3,
            CmpOp::Gt => 4,
            CmpOp::Ge => 6,
        }
    }
}

/// `&&`, `@>`, `<@`, `<<`, `>>`, `&<`, `&>`, `-|-`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOp {
    Overlaps,
    Contains,
    ContainedBy,
    Left,
    Right,
    NotRight,
    NotLeft,
    Adjacent,
}

/// One key of a search's order; the id ascending always follows the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    /// Score descending.
    Score,
    Column { col: u16, desc: bool, nulls_first: bool },
}

/// A row's place in a search's order: its value for each sort key, then its id.
#[derive(Clone, Debug, PartialEq)]
pub struct SortTuple {
    pub keys: Vec<SortValue>,
    pub id: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SortValue {
    Score(f32),
    Value(Value<'static>),
}

impl SortTuple {
    /// Little-endian: the id (u64), the key count (u16), then per key a tag byte (0: a score as
    /// f32 bits; 1: a value in `Value`'s encoding). For a host that keeps the threshold in shared
    /// memory.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(self.id.to_le_bytes());
        b.extend((self.keys.len() as u16).to_le_bytes());
        for k in &self.keys {
            match k {
                SortValue::Score(s) => {
                    b.push(0);
                    b.extend(s.to_bits().to_le_bytes());
                }
                SortValue::Value(v) => {
                    b.push(1);
                    v.encode(&mut b);
                }
            }
        }
        b
    }

    pub fn from_bytes(mut b: &[u8]) -> io::Result<SortTuple> {
        let bad = || bad_input("malformed sort tuple bytes");
        let (id, rest) = b.split_first_chunk::<8>().ok_or_else(bad)?;
        let (n, rest) = rest.split_first_chunk::<2>().ok_or_else(bad)?;
        let (id, n) = (u64::from_le_bytes(*id), u16::from_le_bytes(*n));
        b = rest;
        let mut keys = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let (&tag, rest) = b.split_first().ok_or_else(bad)?;
            b = rest;
            keys.push(match tag {
                0 => {
                    let (s, rest) = b.split_first_chunk::<4>().ok_or_else(bad)?;
                    b = rest;
                    SortValue::Score(f32::from_bits(u32::from_le_bytes(*s)))
                }
                1 => SortValue::Value(Value::decode(&mut b)?),
                _ => return Err(bad()),
            });
        }
        if !b.is_empty() {
            return Err(bad());
        }
        Ok(SortTuple { keys, id })
    }
}

/// The threshold a bounded cursor may skip below: the host's k-th best accepted row's tuple,
/// raised only by the host (in shared memory for parallel workers). The engine only reads it and
/// skips only rows that sort strictly after it.
pub trait SharedThreshold: Send + Sync {
    fn get(&self) -> Option<SortTuple>;
}

// ---- The predicate's plan: what a search over a `Pred` tree reads and evaluates.

/// `p` with the `True`s the host left for its own residual quals folded away, so that a query
/// with heap quals plans as the bare query does: `True` children of `And` are dropped (an empty
/// `And` is `True`), an `Or` or dis-max with a `True` child and no leaf is `True`, and a
/// single-child `And` or `Or` is its child. A dis-max is never collapsed: its child scores apart.
pub(crate) fn simplify(p: Pred) -> Pred {
    fn has_leaf(p: &Pred) -> bool {
        match p {
            Pred::Leaf { .. } => true,
            Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().any(has_leaf),
            Pred::Not(p) => has_leaf(p),
            Pred::Filter(_) | Pred::True => false,
        }
    }
    match p {
        Pred::And(ps) => {
            let mut ps: Vec<Pred> = ps.into_iter().map(simplify).filter(|p| *p != Pred::True).collect();
            match ps.len() {
                0 => Pred::True,
                1 => ps.pop().expect("one"),
                _ => Pred::And(ps),
            }
        }
        Pred::Or(ps) => {
            let mut ps: Vec<Pred> = ps.into_iter().map(simplify).collect();
            if ps.contains(&Pred::True) && !ps.iter().any(has_leaf) {
                return Pred::True;
            }
            match ps.len() {
                1 => ps.pop().expect("one"),
                _ => Pred::Or(ps),
            }
        }
        Pred::DisMax(ps) => {
            let ps: Vec<Pred> = ps.into_iter().map(simplify).collect();
            if ps.contains(&Pred::True) && !ps.iter().any(has_leaf) {
                return Pred::True;
            }
            Pred::DisMax(ps)
        }
        Pred::Not(p) => Pred::Not(Box::new(simplify(*p))),
        p => p,
    }
}

/// How many `Leaf` nodes `p` has (what `Cursor::leaves` numbers, depth-first).
#[allow(dead_code)] // the leaf results (foundation task 11) number them
pub(crate) fn count_leaves(p: &Pred) -> usize {
    match p {
        Pred::Leaf { .. } => 1,
        Pred::And(ps) | Pred::Or(ps) | Pred::DisMax(ps) => ps.iter().map(count_leaves).sum(),
        Pred::Not(p) => count_leaves(p),
        Pred::Filter(_) | Pred::True => 0,
    }
}

/// A `Pred` over the plan's leaves and filters.
#[derive(Clone, Debug)]
pub(crate) enum PNode {
    Leaf(usize),
    Filter(usize),
    And(Vec<PNode>),
    Or(Vec<PNode>),
    Not(Box<PNode>),
    DisMax(Vec<PNode>),
    True,
}

/// One leaf: its field, its query as a tree over the plan's terms, how it scores, and its
/// distinct positive terms (those that score).
#[derive(Clone, Debug)]
pub(crate) struct LeafPlan {
    pub(crate) field: u16,
    pub(crate) node: crate::Node,
    pub(crate) weight: Weighting,
    pub(crate) positive: Vec<(usize, f64)>, // each scoring term and its weight
}

/// A `Pred` compiled for search: its terms, distinct by (field, term), its leaves and its tree.
#[derive(Clone, Debug)]
pub(crate) struct PredPlan {
    pub(crate) terms: Vec<(u16, String)>,
    pub(crate) leaves: Vec<LeafPlan>,
    pub(crate) filters: Vec<Filter>,
    pub(crate) root: PNode,
    /// Every TRUE row holds some plan term, so only blocks where one occurs are read.
    pub(crate) needs_term: bool,
    /// The most any row can score (the composed bound); at most 0, nothing is pruned.
    pub(crate) upper: f64,
}

impl PredPlan {
    /// The plan of `p`, whose leaves' patterns are expanded already.
    pub(crate) fn new(p: &Pred) -> PredPlan {
        let mut plan = PredPlan { terms: Vec::new(), leaves: Vec::new(), filters: Vec::new(), root: PNode::True, needs_term: false, upper: 0.0 };
        let mut slot: std::collections::HashMap<(u16, String), usize> = Default::default();
        plan.root = plan.node(p, &mut slot);
        plan.needs_term = plan.needs(&plan.root);
        plan
    }

    fn node(&mut self, p: &Pred, slot: &mut std::collections::HashMap<(u16, String), usize>) -> PNode {
        match p {
            Pred::Leaf { field, query, weight } => {
                let (mut local, mut lslot) = (Vec::new(), Default::default());
                let node = crate::Node::new(query, &mut local, &mut lslot);
                let global: Vec<usize> = local
                    .iter()
                    .map(|t| {
                        *slot.entry((*field, t.to_string())).or_insert_with(|| {
                            self.terms.push((*field, t.to_string()));
                            self.terms.len() - 1
                        })
                    })
                    .collect();
                let positive = query.positive_weighted().iter().map(|&(t, w)| (global[local.iter().position(|l| *l == t).expect("a term of the query")], w)).collect();
                self.leaves.push(LeafPlan { field: *field, node: node.remap(&|t| global[t]), weight: *weight, positive });
                PNode::Leaf(self.leaves.len() - 1)
            }
            Pred::Filter(f) => {
                self.filters.push(f.clone());
                PNode::Filter(self.filters.len() - 1)
            }
            Pred::And(ps) => PNode::And(ps.iter().map(|p| self.node(p, slot)).collect()),
            Pred::Or(ps) => PNode::Or(ps.iter().map(|p| self.node(p, slot)).collect()),
            Pred::DisMax(ps) => PNode::DisMax(ps.iter().map(|p| self.node(p, slot)).collect()),
            Pred::Not(p) => PNode::Not(Box::new(self.node(p, slot))),
            Pred::True => PNode::True,
        }
    }

    fn needs(&self, n: &PNode) -> bool {
        match n {
            PNode::Leaf(i) => self.leaves[*i].node.needs_term(),
            PNode::And(ks) => ks.iter().any(|k| self.needs(k)),
            PNode::Or(ks) | PNode::DisMax(ks) => ks.iter().all(|k| self.needs(k)),
            PNode::Not(_) | PNode::Filter(_) | PNode::True => false,
        }
    }
}

/// How `collapse` changed a tree: not at all, or several leaves on one field folded into one
/// under AND (each original leaf TRUE wherever the fold is) or under OR (each can differ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Collapsed {
    No,
    And(usize),
    Or(usize),
}

/// An AND or OR of BM25 leaves on one field, with no patterns and no scoring term in two of
/// them, as one leaf of the AND or OR of their queries: the same rows (a leaf is TRUE where its
/// query matches and its field isn't NULL), the same scores (each term scores once either way).
pub(crate) fn collapse(p: Pred) -> (Pred, Collapsed) {
    fn plain(q: &Query) -> bool {
        match q {
            Query::Term(_) | Query::Phrase(_) => true,
            Query::And(qs) | Query::Or(qs) => qs.iter().all(plain),
            Query::Not(q) | Query::Boost(q, _) => plain(q),
            _ => false, // patterns, which expand per segment; All
        }
    }
    let (and, ps) = match &p {
        Pred::And(ps) => (true, ps),
        Pred::Or(ps) => (false, ps),
        _ => return (p, Collapsed::No),
    };
    // nothing to fold (an empty OR stays, matching nothing), or more leaves than `Cursor::leaves`
    // numbers without the general path
    if !(2..=64).contains(&ps.len()) {
        return (p, Collapsed::No);
    }
    // Under OR a row can hold a leaf's terms without the leaf matching (a phrase, an AND), and
    // only matching leaves score: folded, those terms would score. So OR folds only leaves that
    // match exactly where they hold one of their terms.
    fn any_term(q: &Query) -> bool {
        match q {
            Query::Term(_) => true,
            Query::Or(qs) => qs.iter().all(any_term),
            Query::Boost(q, _) => any_term(q),
            _ => false,
        }
    }
    let mut field = None;
    let mut seen = std::collections::HashSet::new();
    for c in ps {
        let Pred::Leaf { field: f, query, weight: Weighting::Bm25 } = c else { return (p, Collapsed::No) };
        if *field.get_or_insert(*f) != *f || !query.leaf_path() || !plain(query) || (!and && !any_term(query)) || !query.positive_terms().into_iter().all(|t| seen.insert(t.to_string())) {
            return (p, Collapsed::No);
        }
    }
    let n = ps.len();
    let qs: Vec<Query> = ps.iter().map(|c| match c {
        Pred::Leaf { query, .. } => query.clone(),
        _ => unreachable!("checked above"),
    }).collect();
    // flat: a one-child AND or OR is its child, and nested ANDs (ORs) join the outer one, so the
    // folded leaf plans as the single query it is (a flat OR or AND of terms takes the fast shapes)
    fn flat(q: Query, and: bool, out: &mut Vec<Query>) {
        match q {
            Query::And(mut qs) | Query::Or(mut qs) if qs.len() == 1 => flat(qs.pop().expect("one"), and, out),
            Query::And(qs) if and && !qs.is_empty() => qs.into_iter().for_each(|q| flat(q, and, out)),
            Query::Or(qs) if !and => qs.into_iter().for_each(|q| flat(q, and, out)),
            q => out.push(q),
        }
    }
    let mut flattened = Vec::new();
    qs.into_iter().for_each(|q| flat(q, and, &mut flattened));
    let query = if and { Query::And(flattened) } else { Query::Or(flattened) };
    (Pred::Leaf { field: field.expect("two leaves or more"), query, weight: Weighting::Bm25 }, if and { Collapsed::And(n) } else { Collapsed::Or(n) })
}
