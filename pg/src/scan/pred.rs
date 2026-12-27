//! A table's restrictions as one tree (spec "The predicate plan"; plan Task 6): negation normal
//! form, `==>` leaves on the chosen index's fields, filters on its covered columns that meet the
//! frozen pushdown rules, and residuals for everything else. The tree keeps everything; the
//! engine's `Pred` is derived from it at execution with each residual replaced by `True`.

use std::collections::BTreeSet;

use bitbm25::{ArrayOp, CmpOp, ColumnKind, Filter, Pred, RangeOp, RangeTest, Value};
use pgrx::prelude::*;
use pgrx::PgList;

use crate::descriptor::Descriptor;
use crate::scan::MatchOps;
use crate::scan::Elements;

/// Why a restriction (or part of one) stays a heap qual. Each has a fixed message for EXPLAIN and
/// the planner warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Rule {
    UncoveredColumn = 1,
    VolatileExpression,
    SubLink,
    SecurityQual,
    NonDefaultOperator,
    CrossTypeOperand,
    NondeterministicCollation,
    KeywordOrderNeedsCCollation,
    NumericJsonCast,
    NumericConstantNotAtScale,
    MultiValuedColumn,
    NotOverResidual,
    OtherIndex,
    Unrecognized,
    AggregateUnsupported,
    GroupKeyUnsupported,
    JsonPathNotIndexed,
}

impl Rule {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Rule::UncoveredColumn => "column not covered by the index",
            Rule::VolatileExpression => "volatile expression",
            Rule::SubLink => "subquery",
            Rule::SecurityQual => "row-level security or security-barrier qual",
            Rule::NonDefaultOperator => "operator is not the column type's default btree operator",
            Rule::CrossTypeOperand => "operand of another type than the column",
            Rule::NondeterministicCollation => "nondeterministic collation",
            Rule::KeywordOrderNeedsCCollation => "keyword order needs the C or POSIX collation",
            Rule::NumericJsonCast => "::numeric casts on jsonb are never pushed down",
            Rule::NumericConstantNotAtScale => "numeric constant not representable in the index (not at the column's scale)",
            Rule::MultiValuedColumn => "array operator not pushed down",
            Rule::NotOverResidual => "NOT over a restriction that isn't pushed down",
            Rule::OtherIndex => "==> on a column of another index",
            Rule::Unrecognized => "expression the index doesn't evaluate",
            Rule::AggregateUnsupported => "aggregate not computed in the index",
            Rule::GroupKeyUnsupported => "GROUP BY key not computed in the index",
            Rule::JsonPathNotIndexed => "jsonb path past the discovery limits (depth 20, 1,000 paths)",
        }
    }

    fn from_u8(b: u8) -> Rule {
        use Rule::*;
        [UncoveredColumn, VolatileExpression, SubLink, SecurityQual, NonDefaultOperator, CrossTypeOperand, NondeterministicCollation, KeywordOrderNeedsCCollation, NumericJsonCast, NumericConstantNotAtScale, MultiValuedColumn, NotOverResidual, OtherIndex, Unrecognized, AggregateUnsupported, GroupKeyUnsupported, JsonPathNotIndexed]
            .get(b as usize - 1)
            .copied()
            .unwrap_or(Unrecognized)
    }
}

/// What a filter tests. On an array column `Cmp` is `ANY` (the engine's own reading), `All` is
/// `ALL`, and `Range(Overlaps)` is `&&`; `Bound` is `lower(col)`/`upper(col)` compared, `Test` a
/// range's `isempty`/`lower_inf`/`upper_inf`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterKind {
    Cmp(CmpOp),
    In,
    Prefix,
    IsNull,
    Range(RangeOp),
    All(CmpOp),
    Array(ArrayOp),
    Bound { upper: bool, op: CmpOp },
    Test(RangeTest),
}

/// The logical tree: NNF, with `Not` only directly above an atom.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PlanPred {
    And(Vec<PlanPred>),
    Or(Vec<PlanPred>),
    Not(Box<PlanPred>),
    Leaf(u16),
    /// A `==>` on a jsonb path not discovered at planning; resolved at execution.
    Absent(u16),
    /// `col` is a column of source `src`'s descriptor (0: the scan's index).
    Filter { kind: FilterKind, col: u16, arg: u16, json_typed: bool, src: u8 },
    Residual { clause: u16, rule: Rule },
    True,
    False,
    /// `bitbm25.disjunction_max(ARRAY[..])`: TRUE where any child is (SQL's OR); a row scores its
    /// best child holding a TRUE leaf (the tie-breaker is rewritten into weighted copies).
    DisMax(Vec<PlanPred>),
}

/// Where a leaf searches.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LeafTarget {
    Field(u16),
    /// (index column, jsonb path): resolved against the descriptor at execution.
    Path(i16, Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LeafEntry {
    pub(crate) target: LeafTarget,
    /// custom_exprs index of the query text and of the indexed expression (for the Matcher).
    pub(crate) query: u16,
    pub(crate) key: u16,
    pub(crate) in_tree: bool,
    /// This occurrence's weight (1 unless a dis-max tie-breaker's side), applied by `to_engine`.
    pub(crate) weight: f32,
    /// A dis-max tie-breaker's copy: the original leaf it copies (`bitbm25.leaf` reads that one).
    pub(crate) copy_of: Option<u16>,
    /// Tie-breakers known only at execution, at most two (a tie-breaking dis-max nests inside at
    /// most one other): each its custom_exprs index and whether this side weighs `1 - t` (else
    /// `t`); the factors multiply.
    pub(crate) tie: Vec<(u16, bool)>,
    /// `col ==> ANY (array)`: the query is the OR of the array's elements (`query` is the array).
    pub(crate) array: bool,
    /// The array is a non-empty constant (an empty one can't make a NOT of it TRUE everywhere).
    pub(crate) nonempty_const: bool,
    /// The index answering it: 0 the scan's, k the plan's k-th other source (leaves on several
    /// indexes, Tasks 16-17); `target` is a field of that index's descriptor.
    pub(crate) source: u8,
}

/// What an `==> ANY` leaf's array holds this execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayState {
    Null,
    Empty,
    Elements { null_element: bool },
}

/// SQL's `= ANY` value of an array leaf on a row, from the engine's (or the Matcher's) answer
/// (query-shape spec, "`==> ANY (..)`"): a NULL array is UNKNOWN; an empty one FALSE, NULL fields
/// too; otherwise TRUE where the OR of the elements is TRUE, else UNKNOWN if the field is NULL
/// or an element is NULL, else FALSE. The one rule every path applies.
pub(crate) fn array_value(state: ArrayState, true_on_row: bool, field_is_null: bool) -> bitbm25::Truth {
    use bitbm25::Truth;
    match state {
        ArrayState::Null => Truth::Unknown,
        ArrayState::Empty => Truth::False,
        _ if true_on_row => Truth::True,
        ArrayState::Elements { null_element } if field_is_null || null_element => Truth::Unknown,
        ArrayState::Elements { .. } => Truth::False,
    }
}

/// A table's tree: the logical tree, its leaves, the expressions it refers to by index, the
/// texts of its residuals, and the ordinals of leaves that are a whole top-level restriction.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tree {
    pub(crate) pred: PlanPred,
    pub(crate) leaves: Vec<LeafEntry>,
    pub(crate) residuals: Vec<String>,
    pub(crate) implied: Vec<u16>,
}

/// What the planner hands over to build a tree.
pub(crate) struct Built {
    pub(crate) tree: Tree,
    /// Expressions the tree refers to by index (query texts, indexed expressions, filter values).
    pub(crate) exprs: Vec<*mut pg_sys::Node>,
    /// Each leaf's `==>` expression, for the qual rewrite (`equal()` matching).
    pub(crate) leaf_exprs: Vec<*mut pg_sys::Node>,
    /// Each residual's clause (by `Residual.clause`) and its restriction's security level, for
    /// bitmap sources (planning only).
    pub(crate) residual_nodes: Vec<(*mut pg_sys::Node, u32)>,
}

/// The context of a build.
struct Ctx<'a> {
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    index: *mut pg_sys::IndexOptInfo,
    desc: &'a Descriptor,
    /// The plan's other sources (leaves on several indexes), each with its descriptor.
    others: &'a [(*mut pg_sys::IndexOptInfo, &'a Descriptor)],
    ops: MatchOps,
    out: Built,
    /// An aggregate's FILTER, whose `==>`s `shape::bind_outside` has bound: each is a leaf again.
    filter: bool,
    /// dis-max tie-breaker rewrites around the walk now (each copies its subtree)
    tie_depth: u32,
    /// The security level of the restriction walked now.
    level: u32,
    /// The outputs (`paramIds`) of the subplans whose tests are walked now.
    outputs: Vec<*mut pg_sys::List>,
}

/// A covered column an expression is: its engine column, its kind (an array's element kind; a
/// bound's element kind), the Postgres type it compares as (text for keywords, the array type of
/// an array, the element type of a bound), its collation, and its shape.
#[derive(Clone)]
pub(crate) struct Col {
    pub(crate) col: u16,
    pub(crate) kind: ColumnKind,
    pub(crate) json_typed: bool,
    pub(crate) ty: pg_sys::Oid,
    pub(crate) collation: pg_sys::Oid,
    pub(crate) multi: bool,
    /// `lower(col)` (Some(false)) or `upper(col)` (Some(true)) of a range column.
    pub(crate) bound: Option<bool>,
}

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    unsafe { (*n).type_ }
}

unsafe fn args2(n: *mut pg_sys::Node) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: an OpExpr's argument list.
    unsafe {
        let l = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args);
        (l.len() == 2).then(|| (l.at(0).unwrap(), l.at(1).unwrap()))
    }
}

/// A `==>`'s two sides: an OpExpr's arguments, or an `==> ANY`'s (column, array).
pub(crate) unsafe fn match_args(n: *mut pg_sys::Node) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: the node's own argument list, by its tag.
    unsafe {
        let args = match tag(n) {
            pg_sys::NodeTag::T_OpExpr => (*n.cast::<pg_sys::OpExpr>()).args,
            pg_sys::NodeTag::T_ScalarArrayOpExpr => (*n.cast::<pg_sys::ScalarArrayOpExpr>()).args,
            _ => return None,
        };
        let l = PgList::<pg_sys::Node>::from_pg(args);
        (l.len() == 2).then(|| (l.at(0).unwrap(), l.at(1).unwrap()))
    }
}

/// Most `==>` leaves one table's tree may hold (dis-max tie-breaker copies included): plan
/// numbers are u16, and every leaf is a search of its own at execution.
pub(crate) const MAX_LEAVES: usize = 4096;

/// `query-too-many-leaves` (54000).
fn too_many_leaves(n: usize) -> ! {
    crate::diag::Diag::new("query-too-many-leaves", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("a table's restrictions may hold {MAX_LEAVES} ==> leaves (dis-max tie-breaker copies included), not {n}"))
        .hint("Use fewer ==> on the table, or a dis-max with tie_breaker 0 (no copies); several words in one ==> are one leaf.")
        .raise()
}

/// Source `k` of a scan (its indexes and bitmaps, `n` in all) as a plan number: past 256 is
/// refused, never wrapped onto another source.
pub(crate) fn source_number(k: usize, n: usize) -> u8 {
    u8::try_from(k).unwrap_or_else(|_| {
        crate::diag::Diag::new("query-too-many-leaves", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("a scan may combine 256 indexes; this table's restrictions need {n}"))
            .hint("Put the searched columns in fewer bitbm25 indexes: one index holds many columns.")
            .raise()
    })
}

/// `n` as a plan number; one past u16 is refused, never wrapped.
fn n16(n: usize, what: &str) -> u16 {
    u16::try_from(n).unwrap_or_else(|_| {
        crate::diag::Diag::new("query-too-many-leaves", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("a table's restrictions hold too many {what} for one scan ({n})"))
            .hint("Split the query.")
            .raise()
    })
}

/// A `bitbm25.disjunction_max(ARRAY[..], ..)` call's elements, if `n` is one.
unsafe fn dismax_elements(n: *mut pg_sys::Node) -> Option<*mut pg_sys::List> {
    // SAFETY: a FuncExpr's arguments, by tag.
    unsafe {
        if tag(n) != pg_sys::NodeTag::T_FuncExpr || Some((*n.cast::<pg_sys::FuncExpr>()).funcid) != crate::scan::shape::dismax_oid() {
            return None;
        }
        let first = strip(PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::FuncExpr>()).args).at(0)?);
        (tag(first) == pg_sys::NodeTag::T_ArrayExpr).then(|| (*first.cast::<pg_sys::ArrayExpr>()).elements)
    }
}

/// `dismax-tie-breaker-out-of-range` (22023).
pub(crate) fn tie_out_of_range(t: Option<f32>) -> ! {
    let what = t.map_or("a NULL or a value that varies by row".to_string(), |t| t.to_string());
    crate::diag::Diag::new("dismax-tie-breaker-out-of-range", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("a dis-max tie-breaker must be between 0 and 1, not {what}"))
        .hint("Give a value between 0 and 1.")
        .raise()
}

/// Every leaf ordinal under `p`.
fn collect_leaves(p: &PlanPred, out: &mut Vec<u16>) {
    match p {
        PlanPred::Leaf(i) | PlanPred::Absent(i) => out.push(*i),
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| collect_leaves(c, out)),
        PlanPred::Not(c) => collect_leaves(c, out),
        _ => {}
    }
}

/// `p` with each leaf renumbered by `map`.
fn renumber(p: &PlanPred, map: &std::collections::HashMap<u16, u16>) -> PlanPred {
    match p {
        PlanPred::Leaf(i) => PlanPred::Leaf(map[i]),
        PlanPred::Absent(i) => PlanPred::Absent(map[i]),
        PlanPred::And(v) => PlanPred::And(v.iter().map(|c| renumber(c, map)).collect()),
        PlanPred::Or(v) => PlanPred::Or(v.iter().map(|c| renumber(c, map)).collect()),
        PlanPred::DisMax(v) => PlanPred::DisMax(v.iter().map(|c| renumber(c, map)).collect()),
        PlanPred::Not(c) => PlanPred::Not(Box::new(renumber(c, map))),
        other => other.clone(),
    }
}

/// `query-array-form-unsupported` (0A000), at planning.
pub(crate) fn array_form_unsupported(what: &str) -> ! {
    crate::diag::Diag::new("query-array-form-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what}: not supported"))
        .hint("Rewrite with unnest: EXISTS (SELECT 1 FROM unnest(arr) AS q(t) WHERE col ==> q.t) for ANY; the docs page gives the ALL form and its NULL-element caveat.")
        .raise()
}

/// The element count of a constant text[] (NULL elements counted).
unsafe fn const_text_array_len(n: *mut pg_sys::Node) -> usize {
    // SAFETY: a non-NULL Const of an array of text.
    unsafe {
        let c = n.cast::<pg_sys::Const>();
        pgrx::Array::<&str>::from_polymorphic_datum((*c).constvalue, false, (*c).consttype).map_or(1, |a| a.len())
    }
}

/// Strips binary-compatible relabeling (`varchar` read as `text`).
pub(crate) unsafe fn strip(mut n: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: a node.
    unsafe {
        while !n.is_null() && tag(n) == pg_sys::NodeTag::T_RelabelType {
            n = (*n.cast::<pg_sys::RelabelType>()).arg.cast();
        }
    }
    n
}

impl<'a> Ctx<'a> {
    fn expr(&mut self, n: *mut pg_sys::Node) -> u16 {
        self.out.exprs.push(n);
        n16(self.out.exprs.len() - 1, "expressions")
    }

    /// The number of the leaf just pushed; past `MAX_LEAVES`, `query-too-many-leaves`.
    fn leaf_number(&self) -> u16 {
        let n = self.out.tree.leaves.len();
        if n > MAX_LEAVES {
            too_many_leaves(n);
        }
        n16(n - 1, "leaves")
    }

    fn residual(&mut self, n: *mut pg_sys::Node, rule: Rule) -> PlanPred {
        // every ==> inside it gets a per-row value (`bitbm25.leaf`), whatever kind of atom it is
        // (`(a ==> q) IS NULL`, `(a ==> q) = true`): never the operator, which raises
        // SAFETY: a planner expression.
        unsafe { self.register_nested_leaves(n) };
        // SAFETY: deparsing a planner expression for display.
        let text = unsafe { deparse(self.root, self.rel, n) };
        self.out.tree.residuals.push(text);
        self.out.residual_nodes.push((n, self.level));
        PlanPred::Residual { clause: n16(self.out.tree.residuals.len() - 1, "restrictions"), rule }
    }

    /// The index column (0-based) `n` is, if any.
    unsafe fn index_column(&self, n: *mut pg_sys::Node) -> Option<usize> {
        // SAFETY: the planner's index info.
        unsafe { (0..(*self.index).nkeycolumns as usize).find(|&c| pg_sys::match_index_to_operand(n, c as i32, self.index)) }
    }

    /// The source answering a `==>` on `left` and its target there: the scan's index first, then
    /// the plan's other sources in order; None when none holds it as a text field or jsonb path.
    unsafe fn target_of(&mut self, left: *mut pg_sys::Node) -> Option<(u8, LeafTarget)> {
        let main = (self.index, self.desc);
        let mut found = None;
        for k in 0..=self.others.len() {
            (self.index, self.desc) = if k == 0 { main } else { self.others[k - 1] };
            // SAFETY: as above, over source k's index.
            let t = unsafe { self.leaf_target(left) };
            if let Some(t) = t {
                found = Some((source_number(k, self.others.len() + 1), t));
                break;
            }
        }
        (self.index, self.desc) = main;
        found
    }

    /// Where a `==>` on `doc` reads this index (`bind_on`): a text field, or a jsonb column's path.
    unsafe fn leaf_target(&self, doc: *mut pg_sys::Node) -> Option<LeafTarget> {
        // SAFETY: the planner's index info and an expression of its relation.
        match unsafe { bind_on(self.index, doc) }? {
            KeyBind::Text(k) => self.desc.base.fields.iter().position(|f| f.column == k as i16 + 1).map(|f| LeafTarget::Field(f as u16)),
            KeyBind::Path(k, path) => Some(LeafTarget::Path(k as i16 + 1, path)),
        }
    }

    /// Source `k`'s descriptor.
    fn source_desc(&self, k: u8) -> &'a Descriptor {
        if k == 0 { self.desc } else { self.others[k as usize - 1].1 }
    }

    /// A filter atom built on the first source whose covered columns hold one of its operands
    /// (the scan's index first, then the plan's others: leaves on several indexes, filter
    /// sources), its filters marked with that source.
    unsafe fn on_source(&mut self, n: *mut pg_sys::Node, build: impl Fn(&mut Self, *mut pg_sys::Node) -> PlanPred) -> PlanPred {
        if self.others.is_empty() {
            return build(self, n);
        }
        // SAFETY: planner nodes, read by their tags; `covered` only reads.
        let k = unsafe {
            let ops: Vec<*mut pg_sys::Node> = match tag(n) {
                pg_sys::NodeTag::T_OpExpr => PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args).ptrs().collect(),
                pg_sys::NodeTag::T_ScalarArrayOpExpr => PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::ScalarArrayOpExpr>()).args).ptrs().take(1).collect(),
                pg_sys::NodeTag::T_NullTest => vec![(*n.cast::<pg_sys::NullTest>()).arg.cast()],
                pg_sys::NodeTag::T_FuncExpr => PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::FuncExpr>()).args).ptrs().take(1).collect(),
                _ => vec![n],
            };
            let main = (self.index, self.desc);
            let k = (0..=self.others.len()).find(|&k| {
                (self.index, self.desc) = if k == 0 { main } else { self.others[k - 1] };
                ops.iter().any(|&o| self.covered(o).is_ok())
            });
            (self.index, self.desc) = main;
            k.unwrap_or(0)
        };
        if k == 0 {
            return build(self, n);
        }
        let main = (self.index, self.desc);
        (self.index, self.desc) = self.others[k - 1];
        let mut p = build(self, n);
        (self.index, self.desc) = main;
        fn mark(p: &mut PlanPred, k: u8) {
            match p {
                PlanPred::Filter { src, .. } => *src = k,
                PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter_mut().for_each(|c| mark(c, k)),
                PlanPred::Not(c) => mark(c, k),
                _ => {}
            }
        }
        mark(&mut p, source_number(k, self.others.len() + 1));
        p
    }

    /// Whether `n` is a value the scan can evaluate once at its start: no Var of any level, no
    /// volatile function, no subquery.
    unsafe fn is_value(&self, n: *mut pg_sys::Node) -> Result<(), Rule> {
        // SAFETY: planner expression walkers.
        unsafe {
            if pg_sys::contain_volatile_functions(n) {
                return Err(Rule::VolatileExpression);
            }
            if pg_sys::contain_subplans(n) {
                return Err(Rule::SubLink);
            }
            if !pg_sys::pull_varnos(self.root, n).is_null() || pg_sys::contain_var_clause(n) {
                return Err(Rule::UncoveredColumn);
            }
        }
        Ok(())
    }

    /// A jsonb path `n` reads on one of this index's jsonb columns (`json_key_path`): the column
    /// (1-based) and the path.
    unsafe fn json_path(&self, n: *mut pg_sys::Node) -> Option<(i16, Vec<String>)> {
        // SAFETY: the planner's index info and an expression of its relation.
        unsafe { json_key_path(key_types(self.index), |n, k| pg_sys::match_index_to_operand(n, k as i32, self.index), n).map(|(k, p)| (k as i16 + 1, p)) }
    }

    /// Classifies an atom (no AND/OR; a NOT only as the caller's).
    unsafe fn atom(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: planner nodes, read by their tags.
        unsafe {
            let n = strip(n);
            match tag(n) {
                pg_sys::NodeTag::T_OpExpr if self.ops.has((*n.cast::<pg_sys::OpExpr>()).opno) => self.leaf(n),
                pg_sys::NodeTag::T_OpExpr => self.on_source(n, |c, n| c.op_filter(n)),
                pg_sys::NodeTag::T_ScalarArrayOpExpr if self.ops.has((*n.cast::<pg_sys::ScalarArrayOpExpr>()).opno) => self.any_leaf(n),
                pg_sys::NodeTag::T_ScalarArrayOpExpr => self.on_source(n, |c, n| c.in_filter(n)),
                pg_sys::NodeTag::T_NullTest => self.on_source(n, |c, n| c.null_test(n)),
                pg_sys::NodeTag::T_Var => self.on_source(n, |c, n| c.column_filter(n, FilterKind::Cmp(CmpOp::Eq), None, Some(true))),
                pg_sys::NodeTag::T_FuncExpr if Some((*n.cast::<pg_sys::FuncExpr>()).funcid) == crate::scan::shape::dismax_oid() => self.dismax(n),
                pg_sys::NodeTag::T_FuncExpr if crate::scan::shape::match_bound_oids().is_some_and(|m| m.contains(&(*n.cast::<pg_sys::FuncExpr>()).funcid)) => if self.filter { self.filter_leaf(n) } else { self.bound_leaf(n) },
                pg_sys::NodeTag::T_FuncExpr => self.on_source(n, |c, n| c.range_test(n)),
                _ => self.unrecognized(n),
            }
        }
    }

    /// An atom the index doesn't evaluate.
    unsafe fn unrecognized(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            self.register_nested_leaves(n);
            self.residual(n, if pg_sys::contain_subplans(n) { Rule::SubLink } else { Rule::Unrecognized })
        }
    }

    /// `x ==> q`.
    unsafe fn leaf(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let Some((left, right)) = args2(n) else { return self.residual(n, Rule::Unrecognized) };
            self.leaf_on(n, left, right)
        }
    }

    /// A FILTER's `bitbm25.match_bound(document, query, index, column)`: the `==>` or `==> ANY` it was, if this
    /// index reads the document as the call's index does; else a residual Postgres evaluates.
    unsafe fn filter_leaf(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            match crate::scan::shape::unbound(self.rel, self.index, n.cast()) {
                // (one leaf for an array fixed for the execution; Postgres tests one of the row's own columns)
                Some((doc, queries)) if pg_sys::exprType(queries) == pg_sys::TEXTARRAYOID => if pg_sys::pull_varnos(self.root, queries).is_null() { self.any_on(n, doc, queries) } else { self.unrecognized(n) },
                Some((doc, query)) => self.leaf_on(n, doc, query),
                None => self.unrecognized(n),
            }
        }
    }

    /// The match `n` of `left` with the query `right` on this scan's indexes.
    unsafe fn leaf_on(&mut self, n: *mut pg_sys::Node, left: *mut pg_sys::Node, right: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            // a query that can differ per row (a volatile one, or text from a relation the planner
            // couldn't bind to an index: ruling 26): a residual whose ==> the scan tests per row
            if !pg_sys::pull_varnos(self.root, right).is_null() {
                self.register_nested_leaves(n);
                return self.residual(n, Rule::Unrecognized);
            }
            if pg_sys::contain_volatile_functions(right) {
                self.register_nested_leaves(n);
                return self.residual(n, Rule::VolatileExpression);
            }
            if pg_sys::contain_subplans(right) {
                self.register_nested_leaves(n);
                return self.residual(n, Rule::SubLink);
            }
            let Some((source, target)) = self.target_of(left) else { return self.residual(n, Rule::OtherIndex) };
            let d = self.source_desc(source);
            let absent = match &target {
                // (a FILTER's match can be tested on each row, which reads the path itself)
                LeafTarget::Path(col, path) if self.filter && tag(n) == pg_sys::NodeTag::T_FuncExpr && past_limits(d, *col, path) => return self.residual(n, Rule::JsonPathNotIndexed),
                LeafTarget::Path(col, path) if past_limits(d, *col, path) => path_not_indexed(path),
                LeafTarget::Path(col, path) => !d.paths.iter().any(|p| p.column == *col && &p.path == path),
                LeafTarget::Field(_) => false,
            };
            let (query, key) = (self.expr(right), self.expr(left));
            self.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: true, weight: 1.0, copy_of: None, tie: Vec::new(), array: false, nonempty_const: false, source });
            self.out.leaf_exprs.push(n);
            let i = self.leaf_number();
            if absent { PlanPred::Absent(i) } else { PlanPred::Leaf(i) }
        }
    }

    /// `bitbm25.match_bound(document, query, index, column)` on this index (a join clause of a
    /// parameterized path, the query text an outer row's): a leaf like `==>`'s; on another index,
    /// or with a column that isn't a text field of this one, a residual Postgres evaluates.
    unsafe fn bound_leaf(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let args = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::FuncExpr>()).args);
            let (Some(doc), Some(query), Some(ix)) = (args.at(0), args.at(1), args.at(2)) else { return self.unrecognized(n) };
            let ix = strip(ix);
            let ours = tag(ix) == pg_sys::NodeTag::T_Const && pg_sys::Oid::from((*ix.cast::<pg_sys::Const>()).constvalue.value() as u32) == (*self.index).indexoid;
            // (nor one someone wrote of an array of queries, which the planner binds outside WHERE alone)
            let Some(target) = self.leaf_target(doc).filter(|_| ours && pg_sys::exprType(query) == pg_sys::TEXTOID) else { return self.unrecognized(n) };
            if pg_sys::contain_volatile_functions(query) || pg_sys::contain_subplans(query) {
                return self.unrecognized(n);
            }
            // query text from this row (a same-row bind, or a join clause mixing both sides): a
            // residual Postgres evaluates per row, never a leaf read once at the scan's start
            if pg_sys::bms_is_member((*self.rel).relid as i32, pg_sys::pull_varnos(self.root, query)) {
                return self.unrecognized(n);
            }
            let source = 0;
            let (query, key) = (self.expr(query), self.expr(doc));
            self.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: true, weight: 1.0, copy_of: None, tie: Vec::new(), array: false, nonempty_const: false, source });
            self.out.leaf_exprs.push(n);
            PlanPred::Leaf(self.leaf_number())
        }
    }

    /// `bitbm25.disjunction_max(ARRAY[..], t)`: dis-max over the elements' subtrees, each in NNF.
    /// The tie-breaker (query-shape ruling 24): a Const folds here (`t = 0` dis-max, `t = 1` OR,
    /// else `Or[DisMax(children weighted 1 - t), children's copies weighted t]`); a Param or stable
    /// expression is that rewrite with each side's factor applied at execution; anything else, or
    /// a constant outside [0, 1], is `dismax-tie-breaker-out-of-range`. Any other first argument
    /// leaves the call a residual.
    unsafe fn dismax(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let Some(elems) = dismax_elements(n) else { return self.unrecognized(n) };
            let args = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::FuncExpr>()).args);
            let tie: Option<*mut pg_sys::Node> = args.at(1).map(|a| strip(a));
            // Some(t): known now; None: an expression evaluated at execution
            let t: Option<f32> = match tie {
                None => Some(0.0),
                Some(c) if tag(c) == pg_sys::NodeTag::T_Const => {
                    let c = c.cast::<pg_sys::Const>();
                    let v = (!(*c).constisnull).then(|| f32::from_datum((*c).constvalue, false)).flatten();
                    match v {
                        Some(v) if (0.0..=1.0).contains(&v) => Some(v),
                        _ => tie_out_of_range(v),
                    }
                }
                Some(e) => match self.is_value(e) {
                    Ok(()) => None,
                    Err(_) => tie_out_of_range(None),
                },
            };
            // a tie-breaker's rewrite copies its subtree: two of them may nest, not more
            let rewrites = !matches!(t, Some(t) if t == 0.0 || t == 1.0);
            if rewrites && self.tie_depth >= 2 {
                crate::diag::Diag::new("query-too-many-leaves", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, "a dis-max with a tie-breaker may nest inside at most one other")
                    .hint("Flatten the nesting: list the inner predicates in the outer dis-max, or use tie_breaker 0 (or 1) inside.")
                    .raise();
            }
            self.tie_depth += rewrites as u32;
            let kids: Vec<PlanPred> = PgList::<pg_sys::Node>::from_pg(elems).ptrs().map(|e| self.walk(e)).collect();
            self.tie_depth -= rewrites as u32;
            match t {
                Some(t) if t == 0.0 => return PlanPred::DisMax(kids),
                Some(t) if t == 1.0 => return PlanPred::Or(kids),
                _ => {}
            }
            let tie_expr = match t {
                None => Some(self.expr(tie.unwrap())),
                Some(_) => None,
            };
            // every leaf below is copied once more: bounded before any copy is made
            let mut below = Vec::new();
            kids.iter().for_each(|k| collect_leaves(k, &mut below));
            if self.out.tree.leaves.len() + below.len() > MAX_LEAVES {
                too_many_leaves(self.out.tree.leaves.len() + below.len());
            }
            // the originals take the 1 - t side, their copies (fresh registry entries) the t side
            let mut leaves = Vec::new();
            kids.iter().for_each(|k| collect_leaves(k, &mut leaves));
            let mut map = std::collections::HashMap::new();
            for &i in &leaves {
                let mut copy = self.out.tree.leaves[i as usize].clone();
                copy.copy_of = Some(i);
                match (t, tie_expr) {
                    (Some(t), _) => copy.weight *= t,
                    (_, e) => copy.tie.extend(e.map(|e| (e, false))),
                }
                self.out.tree.leaves.push(copy);
                self.out.leaf_exprs.push(self.out.leaf_exprs[i as usize]);
                map.insert(i, self.leaf_number());
            }
            for &i in &leaves {
                let l = &mut self.out.tree.leaves[i as usize];
                match (t, tie_expr) {
                    (Some(t), _) => l.weight *= 1.0 - t,
                    (_, e) => l.tie.extend(e.map(|e| (e, true))),
                }
            }
            let copies: Vec<PlanPred> = kids.iter().map(|k| renumber(k, &map)).collect();
            let mut or = vec![PlanPred::DisMax(kids)];
            or.extend(copies);
            PlanPred::Or(or)
        }
    }

    /// `col ==> ANY (array)`: one leaf whose query is the OR of the array's elements (spec
    /// "`==> ANY (..)`"). `ALL` and an array that references a relation column are refused; a
    /// constant empty array is FALSE; a volatile one is tested per row.
    unsafe fn any_leaf(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let s = n.cast::<pg_sys::ScalarArrayOpExpr>();
            if !(*s).useOr {
                array_form_unsupported("==> ALL (..) isn't a TIN form");
            }
            let Some((left, right)) = match_args(n) else { return self.residual(n, Rule::Unrecognized) };
            self.any_on(n, left, right)
        }
    }

    /// The match `n` of `left` with any query of the array `right` on this scan's indexes.
    unsafe fn any_on(&mut self, n: *mut pg_sys::Node, left: *mut pg_sys::Node, right: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            if !pg_sys::pull_varnos(self.root, right).is_null() {
                array_form_unsupported("==> ANY (..) whose array references a column");
            }
            if pg_sys::contain_volatile_functions(right) || pg_sys::contain_subplans(right) {
                self.register_nested_leaves(n);
                return self.residual(n, if pg_sys::contain_subplans(right) { Rule::SubLink } else { Rule::VolatileExpression });
            }
            let r = strip(right);
            let constant = (tag(r) == pg_sys::NodeTag::T_Const && !(*r.cast::<pg_sys::Const>()).constisnull).then(|| const_text_array_len(r));
            if constant == Some(0) {
                return PlanPred::False;
            }
            let Some((source, target)) = self.target_of(left) else { return self.residual(n, Rule::OtherIndex) };
            if let LeafTarget::Path(col, path) = &target {
                // (as in `leaf_on`: a FILTER's match can be tested on each row)
                if self.filter && tag(n) == pg_sys::NodeTag::T_FuncExpr && past_limits(self.source_desc(source), *col, path) {
                    return self.residual(n, Rule::JsonPathNotIndexed);
                }
            }
            let (query, key) = (self.expr(right), self.expr(left));
            self.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: true, weight: 1.0, copy_of: None, tie: Vec::new(), array: true, nonempty_const: constant.is_some_and(|k| k > 0), source });
            self.out.leaf_exprs.push(n);
            PlanPred::Leaf(self.leaf_number())
        }
    }

    /// `==>`s inside a residual atom: registered with no place in the tree, so the qual rewrite
    /// can give them a per-row value (from the Matcher), and add no score. Not one whose query is a row
    /// of a subplan, which the scan can't read at its start: `shape::bind_outside` binds it, or it raises.
    unsafe fn register_nested_leaves(&mut self, n: *mut pg_sys::Node) {
        #[pgrx::pg_guard]
        unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> bool {
            // SAFETY: the walker protocol; `cx` is the build's context.
            unsafe {
                if node.is_null() {
                    return false;
                }
                let raw = cx;
                let cx = &mut *raw.cast::<Ctx>();
                let array = tag(node) == pg_sys::NodeTag::T_ScalarArrayOpExpr && cx.ops.has((*node.cast::<pg_sys::ScalarArrayOpExpr>()).opno);
                if array && !(*node.cast::<pg_sys::ScalarArrayOpExpr>()).useOr {
                    array_form_unsupported("==> ALL (..) isn't a TIN form");
                }
                if tag(node) == pg_sys::NodeTag::T_SubPlan {
                    cx.outputs.push((*node.cast::<pg_sys::SubPlan>()).paramIds);
                    let stop = pg_sys::expression_tree_walker_impl(node, Some(walk), raw);
                    (*raw.cast::<Ctx>()).outputs.pop();
                    return stop;
                }
                let known = cx.out.leaf_exprs.iter().any(|&e| std::ptr::eq(e, node));
                if !known && ((tag(node) == pg_sys::NodeTag::T_OpExpr && cx.ops.has((*node.cast::<pg_sys::OpExpr>()).opno)) || array) {
                    if let Some((left, right)) = match_args(node).filter(|&(_, right)| !cx.outputs.iter().any(|&o| crate::scan::shape::given_by(right, o))) {
                        if let Some((source, target)) = cx.target_of(left) {
                            if let LeafTarget::Path(col, path) = &target {
                                if past_limits(cx.source_desc(source), *col, path) {
                                    path_not_indexed(path);
                                }
                            }
                            let (query, key) = (cx.expr(right), cx.expr(left));
                            cx.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: false, weight: 1.0, copy_of: None, tie: Vec::new(), array, nonempty_const: false, source });
                            cx.out.leaf_exprs.push(node);
                        }
                    }
                }
                pg_sys::expression_tree_walker_impl(node, Some(walk), raw)
            }
        }
        // SAFETY: as above.
        unsafe { walk(n, (self as *mut Ctx).cast()) };
    }

    /// The covered column `n` is, if any: an index column under `bitbm25_column_ops` or
    /// `bitbm25_keyword_ops` (arrays too: `multi`), a jsonb path's sub-column (keyword, or typed
    /// through a cast), or `lower(col)`/`upper(col)` of a covered range column (`bound`).
    unsafe fn covered(&self, n: *mut pg_sys::Node) -> Result<Col, Rule> {
        // SAFETY: as above.
        unsafe {
            let n = strip(n);
            if let Some(c) = self.index_column(n) {
                let col = c as i16 + 1;
                return match self.desc.base.columns.iter().position(|d| d.column == col) {
                    Some(j) => {
                        let d = &self.desc.base.columns[j];
                        // a keyword column compares with text's operators (varchar has none); a
                        // keyword array is text[]
                        let ty = if d.kind == ColumnKind::Keyword && !d.multi { pg_sys::TEXTOID } else { d.pg_type };
                        Ok(Col { col: j as u16, kind: d.kind.clone(), json_typed: false, ty, collation: d.collation, multi: d.multi, bound: None })
                    }
                    None => Err(Rule::UncoveredColumn),
                };
            }
            if tag(n) == pg_sys::NodeTag::T_FuncExpr {
                let f = n.cast::<pg_sys::FuncExpr>();
                let upper = match (*f).funcid.to_u32() {
                    pg_sys::F_LOWER_ANYRANGE => false,
                    pg_sys::F_UPPER_ANYRANGE => true,
                    _ => return Err(Rule::UncoveredColumn),
                };
                let args = PgList::<pg_sys::Node>::from_pg((*f).args);
                let c = self.covered(args.at(0).ok_or(Rule::Unrecognized)?)?;
                return match c.kind {
                    ColumnKind::Range(inner) if !c.multi && c.bound.is_none() => Ok(Col { kind: *inner, ty: (*f).funcresulttype, bound: Some(upper), ..c }),
                    _ => Err(Rule::Unrecognized),
                };
            }
            // jsonb: `col ->> 'k'` (keyword), or `(col ->> 'k')::int8|float8|bool` (typed)
            let (inner, cast) = if tag(n) == pg_sys::NodeTag::T_CoerceViaIO {
                ((*n.cast::<pg_sys::CoerceViaIO>()).arg.cast::<pg_sys::Node>(), Some((*n.cast::<pg_sys::CoerceViaIO>()).resulttype))
            } else {
                (n, None)
            };
            let Some((col, path)) = self.json_path(inner) else { return Err(Rule::UncoveredColumn) };
            let Some(at) = self.desc.paths.iter().position(|p| p.column == col && p.path == path) else {
                return Err(if past_limits(self.desc, col, &path) { Rule::JsonPathNotIndexed } else { Rule::UncoveredColumn });
            };
            let (kind, ty) = match cast {
                None => (ColumnKind::Keyword, pg_sys::TEXTOID),
                Some(pg_sys::INT8OID) => (ColumnKind::Int, pg_sys::INT8OID),
                Some(pg_sys::FLOAT8OID) => (ColumnKind::Float, pg_sys::FLOAT8OID),
                Some(pg_sys::BOOLOID) => (ColumnKind::Bool, pg_sys::BOOLOID),
                Some(pg_sys::NUMERICOID) => return Err(Rule::NumericJsonCast),
                Some(_) => return Err(Rule::Unrecognized),
            };
            match self.desc.path_column(at, &kind) {
                Some(c) => Ok(Col { col: c, kind, json_typed: cast.is_some(), ty, collation: pg_sys::exprCollation(inner), multi: false, bound: None }),
                None => Err(Rule::UncoveredColumn),
            }
        }
    }

    /// The filter `kind` on `c` with value `val`, or a residual when `val` is a constant the index
    /// can't represent (a numeric not at the column's scale).
    unsafe fn push_filter(&mut self, n: *mut pg_sys::Node, kind: FilterKind, c: &Col, val: *mut pg_sys::Node) -> PlanPred {
        let f = PlanPred::Filter { kind, col: c.col, arg: 0, json_typed: c.json_typed, src: 0 };
        // SAFETY: a planner expression.
        if unsafe { const_converts(&f, val, self.desc) } == Some(false) {
            return self.residual(n, Rule::NumericConstantNotAtScale);
        }
        PlanPred::Filter { kind, col: c.col, arg: self.expr(val), json_typed: c.json_typed, src: 0 }
    }

    /// The comparison `op` (column side on its left, `val` on its right) on `c`, if it is the
    /// column type's default btree operator on a value of its type (integers of any width), and
    /// for keywords under a deterministic collation (`C`/`POSIX` for an order).
    unsafe fn compare(&self, n: *mut pg_sys::Node, c: &Col, op: pg_sys::Oid, val: *mut pg_sys::Node) -> Result<CmpOp, Rule> {
        // SAFETY: as above.
        unsafe {
            let cmp = btree_cmp(op, c.ty).ok_or(Rule::NonDefaultOperator)?;
            let vt = pg_sys::exprType(strip(val));
            if vt != c.ty && !(c.kind == ColumnKind::Int && is_int(vt)) {
                return Err(Rule::CrossTypeOperand);
            }
            if c.kind == ColumnKind::Keyword {
                let coll = pg_sys::exprInputCollation(n);
                if !deterministic(coll) {
                    return Err(Rule::NondeterministicCollation);
                }
                if !matches!(cmp, CmpOp::Eq | CmpOp::Ne) && !is_c_collation(coll) {
                    return Err(Rule::KeywordOrderNeedsCCollation);
                }
            }
            Ok(cmp)
        }
    }

    /// A comparison `col op value` (either side; `lower(col)`/`upper(col)` too), `col LIKE 'p%'`,
    /// a range operator, or an array operator.
    unsafe fn op_filter(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let Some((l, r)) = args2(n) else { return self.residual(n, Rule::Unrecognized) };
            let opno = (*n.cast::<pg_sys::OpExpr>()).opno;
            // the covered side, the value side, and the operator as if the column were on the left
            let (col_side, val_side, op) = if self.covered(l).is_ok() || self.covered(r).is_err() { (l, r, opno) } else { (r, l, pg_sys::get_commutator(opno)) };
            let c = match self.covered(col_side) {
                Ok(c) => c,
                Err(rule) => {
                    self.register_nested_leaves(n);
                    return self.residual(n, rule);
                }
            };
            if let Err(rule) = self.is_value(val_side) {
                return self.residual(n, rule);
            }
            let func = pg_sys::get_opcode(op).to_u32();
            if c.multi {
                return self.array_op(n, &c, func, val_side);
            }
            let range = match func {
                pg_sys::F_RANGE_OVERLAPS => Some(RangeOp::Overlaps),
                pg_sys::F_RANGE_CONTAINS | pg_sys::F_RANGE_CONTAINS_ELEM => Some(RangeOp::Contains),
                pg_sys::F_RANGE_CONTAINED_BY => Some(RangeOp::ContainedBy),
                pg_sys::F_RANGE_BEFORE => Some(RangeOp::Left),
                pg_sys::F_RANGE_AFTER => Some(RangeOp::Right),
                pg_sys::F_RANGE_OVERLEFT => Some(RangeOp::NotRight),
                pg_sys::F_RANGE_OVERRIGHT => Some(RangeOp::NotLeft),
                pg_sys::F_RANGE_ADJACENT => Some(RangeOp::Adjacent),
                _ => None,
            };
            if let Some(rop) = range {
                if !matches!(c.kind, ColumnKind::Range(_)) || c.bound.is_some() {
                    return self.residual(n, Rule::NonDefaultOperator);
                }
                // the value: a range of the column's type, or (for @>) an element of its subtype
                let vt = pg_sys::exprType(val_side);
                if vt != c.ty && !(rop == RangeOp::Contains && func == pg_sys::F_RANGE_CONTAINS_ELEM) {
                    return self.residual(n, Rule::CrossTypeOperand);
                }
                return self.push_filter(n, FilterKind::Range(rop), &c, val_side);
            }
            if func == pg_sys::F_TEXTLIKE {
                // a byte prefix is LIKE's answer only under a deterministic collation (PG18's LIKE
                // under a nondeterministic one compares by it), the expression's own
                if c.kind != ColumnKind::Keyword || !is_c_collation(c.collation) || !deterministic(pg_sys::exprInputCollation(n)) {
                    return self.residual(n, Rule::KeywordOrderNeedsCCollation);
                }
                let Some(pattern) = const_text(val_side) else { return self.residual(n, Rule::Unrecognized) };
                let Some(prefix) = pattern.strip_suffix('%').filter(|p| !p.contains(['%', '_', '\\'])) else { return self.residual(n, Rule::Unrecognized) };
                let arg = self.expr(make_text_const(prefix));
                return PlanPred::Filter { kind: FilterKind::Prefix, col: c.col, arg, json_typed: c.json_typed, src: 0 };
            }
            let cmp = match self.compare(n, &c, op, val_side) {
                Ok(cmp) => cmp,
                Err(rule) => return self.residual(n, rule),
            };
            let kind = match c.bound {
                Some(upper) => FilterKind::Bound { upper, op: cmp },
                None => FilterKind::Cmp(cmp),
            };
            self.push_filter(n, kind, &c, val_side)
        }
    }

    /// `col && c`, `col @> c`, `col <@ c`, `col = c`, `col <> c` on an array column (`func`, the
    /// operator's as if the column were on the left), with `c` of the column's array type.
    unsafe fn array_op(&mut self, n: *mut pg_sys::Node, c: &Col, func: u32, val: *mut pg_sys::Node) -> PlanPred {
        let kind = match func {
            pg_sys::F_ARRAYOVERLAP => FilterKind::Range(RangeOp::Overlaps),
            pg_sys::F_ARRAYCONTAINS => FilterKind::Array(ArrayOp::Contains),
            pg_sys::F_ARRAYCONTAINED => FilterKind::Array(ArrayOp::ContainedBy),
            pg_sys::F_ARRAY_EQ | pg_sys::F_ARRAY_NE => FilterKind::Array(ArrayOp::Equals),
            _ => return self.residual(n, Rule::MultiValuedColumn),
        };
        // SAFETY: planner nodes and catalog lookups.
        unsafe {
            if pg_sys::exprType(val) != c.ty {
                return self.residual(n, Rule::CrossTypeOperand);
            }
            // element equality under the expression's collation
            if c.kind == ColumnKind::Keyword && !deterministic(pg_sys::exprInputCollation(n)) {
                return self.residual(n, Rule::NondeterministicCollation);
            }
        }
        // SAFETY: as above.
        match unsafe { self.push_filter(n, kind, c, val) } {
            f @ PlanPred::Filter { .. } if func == pg_sys::F_ARRAY_NE => PlanPred::Not(Box::new(f)),
            f => f,
        }
    }

    /// `col = ANY(array)` on a scalar column; `c op ANY(col)` and `c op ALL(col)` on an array
    /// column.
    unsafe fn in_filter(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let s = n.cast::<pg_sys::ScalarArrayOpExpr>();
            let l = PgList::<pg_sys::Node>::from_pg((*s).args);
            let (Some(left), Some(right)) = (l.at(0), l.at(1)) else { return self.residual(n, Rule::Unrecognized) };
            if let Ok(c) = self.covered(right) {
                if c.multi {
                    return self.any_all(n, s, left, c);
                }
            }
            if !(*s).useOr {
                return self.residual(n, Rule::Unrecognized);
            }
            let c = match self.covered(left) {
                Ok(c) if c.multi => return self.residual(n, Rule::MultiValuedColumn),
                Ok(c) if c.bound.is_some() => return self.residual(n, Rule::Unrecognized),
                Ok(c) => c,
                Err(rule) => return self.residual(n, rule),
            };
            if btree_cmp((*s).opno, c.ty) != Some(CmpOp::Eq) {
                return self.residual(n, Rule::NonDefaultOperator);
            }
            if let Err(rule) = self.is_value(right) {
                return self.residual(n, rule);
            }
            if pg_sys::get_element_type(pg_sys::exprType(right)) != c.ty {
                return self.residual(n, Rule::CrossTypeOperand);
            }
            if c.kind == ColumnKind::Keyword && !deterministic(pg_sys::exprInputCollation(n)) {
                return self.residual(n, Rule::NondeterministicCollation);
            }
            let arg = self.expr(right);
            PlanPred::Filter { kind: FilterKind::In, col: c.col, arg, json_typed: c.json_typed, src: 0 }
        }
    }

    /// `val op ANY(col)` / `val op ALL(col)` on array column `c`: the operator compares `val`
    /// with an element, so the filter (element first) takes it mirrored.
    unsafe fn any_all(&mut self, n: *mut pg_sys::Node, s: *mut pg_sys::ScalarArrayOpExpr, val: *mut pg_sys::Node, c: Col) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            if let Err(rule) = self.is_value(val) {
                return self.residual(n, rule);
            }
            let element = Col { ty: pg_sys::get_element_type(c.ty), ..c.clone() };
            let cmp = match self.compare(n, &element, (*s).opno, val) {
                Ok(cmp) => mirror(cmp),
                Err(rule) => return self.residual(n, rule),
            };
            self.push_filter(n, if (*s).useOr { FilterKind::Cmp(cmp) } else { FilterKind::All(cmp) }, &c, val)
        }
    }

    /// `isempty(col)`, `lower_inf(col)`, `upper_inf(col)` on a covered range column.
    unsafe fn range_test(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let f = n.cast::<pg_sys::FuncExpr>();
            let test = match (*f).funcid.to_u32() {
                pg_sys::F_ISEMPTY_ANYRANGE => RangeTest::IsEmpty,
                pg_sys::F_LOWER_INF_ANYRANGE => RangeTest::LowerInf,
                pg_sys::F_UPPER_INF_ANYRANGE => RangeTest::UpperInf,
                _ => return self.unrecognized(n),
            };
            let arg = PgList::<pg_sys::Node>::from_pg((*f).args).at(0);
            match arg.map(|a| self.covered(a)) {
                Some(Ok(c)) if matches!(c.kind, ColumnKind::Range(_)) && !c.multi && c.bound.is_none() => PlanPred::Filter { kind: FilterKind::Test(test), col: c.col, arg: u16::MAX, json_typed: false, src: 0 },
                _ => self.unrecognized(n),
            }
        }
    }

    /// `col IS [NOT] NULL`.
    unsafe fn null_test(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let t = n.cast::<pg_sys::NullTest>();
            let c = match self.covered((*t).arg.cast()) {
                // `lower(col) IS NULL` isn't the column's NULL
                Ok(c) if c.bound.is_some() => return self.residual(n, Rule::Unrecognized),
                Ok(c) => c,
                Err(rule) => return self.residual(n, rule),
            };
            // a jsonb path's sub-columns hold every row's `#>>` value (a row converted before the
            // path existed never had it); a typed one's impurity is True and rechecked
            let not_null = (*t).nulltesttype == pg_sys::NullTestType::IS_NOT_NULL;
            let f = PlanPred::Filter { kind: FilterKind::IsNull, col: c.col, arg: u16::MAX, json_typed: c.json_typed, src: 0 };
            if not_null { PlanPred::Not(Box::new(f)) } else { f }
        }
    }

    /// A bare bool column (`WHERE flag`), as `flag = true`.
    unsafe fn column_filter(&mut self, n: *mut pg_sys::Node, kind: FilterKind, _: Option<()>, value: Option<bool>) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            match self.covered(n) {
                Ok(c) if c.kind == ColumnKind::Bool && !c.multi && c.bound.is_none() => {
                    let arg = self.expr(make_bool_const(value.unwrap_or(true)));
                    PlanPred::Filter { kind, col: c.col, arg, json_typed: c.json_typed, src: 0 }
                }
                Ok(_) => self.residual(n, Rule::Unrecognized),
                Err(rule) => self.residual(n, rule),
            }
        }
    }

    /// Negation normal form: AND/OR kept, NOT pushed down with Postgres's `negate_clause`; a NOT
    /// that stays above an atom is kept only over a leaf or filter.
    unsafe fn walk(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            pg_sys::check_stack_depth();
            pgrx::check_for_interrupts();
            if tag(n) == pg_sys::NodeTag::T_BoolExpr {
                let b = n.cast::<pg_sys::BoolExpr>();
                let args = PgList::<pg_sys::Node>::from_pg((*b).args);
                match (*b).boolop {
                    pg_sys::BoolExprType::AND_EXPR => return PlanPred::And(args.ptrs().map(|a| self.walk(a)).collect()),
                    pg_sys::BoolExprType::OR_EXPR => return PlanPred::Or(args.ptrs().map(|a| self.walk(a)).collect()),
                    _ => {
                        let inner = args.at(0).unwrap();
                        // NOT dis-max(a, b) is NOT (a OR b): no score is left to take a maximum of
                        if let Some(elems) = dismax_elements(strip(inner)) {
                            let or = pg_sys::makeBoolExpr(pg_sys::BoolExprType::OR_EXPR, elems, -1);
                            let mut one = PgList::<pg_sys::Node>::new();
                            one.push(or.cast());
                            return self.walk(pg_sys::makeBoolExpr(pg_sys::BoolExprType::NOT_EXPR, one.into_pg(), -1).cast());
                        }
                        let pushed = pg_sys::negate_clause(inner);
                        // negate_clause returns NOT(x) when it can't push further
                        if tag(pushed) == pg_sys::NodeTag::T_BoolExpr && (*pushed.cast::<pg_sys::BoolExpr>()).boolop == pg_sys::BoolExprType::NOT_EXPR {
                            return match self.atom(inner) {
                                p @ (PlanPred::Leaf(_) | PlanPred::Absent(_) | PlanPred::Filter { .. }) => PlanPred::Not(Box::new(p)),
                                PlanPred::Residual { .. } => {
                                    self.out.tree.residuals.pop();
                                    self.residual(n, Rule::NotOverResidual)
                                }
                                PlanPred::Not(p) => *p,
                                PlanPred::False => PlanPred::True,
                                PlanPred::True => PlanPred::False,
                                other => other,
                            };
                        }
                        return self.walk(pushed);
                    }
                }
            }
            self.atom(n)
        }
    }
}

fn is_int(t: pg_sys::Oid) -> bool {
    matches!(t, pg_sys::INT2OID | pg_sys::INT4OID | pg_sys::INT8OID)
}

pub(crate) fn is_c_collation(c: pg_sys::Oid) -> bool {
    c == pg_sys::C_COLLATION_OID || c == pg_sys::Oid::from(951) // POSIX
}

pub(crate) fn deterministic(c: pg_sys::Oid) -> bool {
    // SAFETY: a catalog lookup of a collation the expression names.
    c == pg_sys::InvalidOid || unsafe { pg_sys::get_collation_isdeterministic(c) }
}

/// `c op e` as `e op' c`.
fn mirror(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        op => op,
    }
}

/// Whether a jsonb path of index column `col` is past the discovery limits of `desc` (spec "jsonb
/// discovery limits"): deeper than `MAX_JSON_DEPTH` keys, or not held while the descriptor holds
/// `MAX_JSON_PATHS` paths. Either way the index never holds it.
pub(crate) fn past_limits(desc: &Descriptor, col: i16, path: &[String]) -> bool {
    path.len() > crate::row::MAX_JSON_DEPTH || (desc.paths.len() >= crate::row::MAX_JSON_PATHS && !desc.paths.iter().any(|p| p.column == col && p.path == path))
}

/// `==>` on a path past the limits (ruling A5): there is nothing to search, and Postgres can't
/// evaluate `==>` per row.
pub(crate) fn path_not_indexed(path: &[String]) -> ! {
    crate::diag::Diag::new("json-path-not-indexed", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("jsonb path {{{}}} is past the index's discovery limits (depth 20, 1,000 paths)", path.join(",")))
        .hint("Index the expression ((meta->>'k')) as its own column.")
        .raise()
}

/// Whether filter `f`'s value `e` converts as the scan will convert it (`filter`), when `e` is a
/// `Const`; None when it isn't (its value comes at execution). Only numeric constants can fail: not
/// at a numeric(p,s) column's scale.
pub(crate) unsafe fn const_converts(f: &PlanPred, e: *mut pg_sys::Node, desc: &Descriptor) -> Option<bool> {
    let PlanPred::Filter { kind, col, .. } = f else { return Some(true) };
    // SAFETY: a planner expression read by its tag.
    unsafe {
        let e = strip(e);
        if tag(e) != pg_sys::NodeTag::T_Const {
            return None;
        }
        let c = e.cast::<pg_sys::Const>();
        let values = [(!(*c).constisnull).then(|| ((*c).constvalue, (*c).consttype))];
        // a filter parses no query: no fields
        let inp = Inputs { values: &values, desc, field_of: &|_| None, fields: &[] };
        Some(filter(&PlanPred::Filter { kind: *kind, col: *col, arg: 0, json_typed: false, src: 0 }, &inp).is_some())
    }
}

/// The comparison `op` is, if it is a member of the default btree opfamily of type `ty` (or, for
/// integers, of `integer_ops`), or the negator of its `=`.
pub(crate) unsafe fn btree_cmp(op: pg_sys::Oid, ty: pg_sys::Oid) -> Option<CmpOp> {
    // SAFETY: catalog lookups.
    unsafe {
        let class = pg_sys::GetDefaultOpClass(ty, pg_sys::BTREE_AM_OID);
        if class == pg_sys::InvalidOid {
            return None;
        }
        let family = pg_sys::get_opclass_family(class);
        let strategy = |o: pg_sys::Oid| pg_sys::get_op_opfamily_strategy(o, family);
        let cmp = match strategy(op) {
            1 => CmpOp::Lt,
            2 => CmpOp::Le,
            3 => CmpOp::Eq,
            4 => CmpOp::Ge,
            5 => CmpOp::Gt,
            _ => {
                let neg = pg_sys::get_negator(op);
                return (neg != pg_sys::InvalidOid && strategy(neg) == 3).then_some(CmpOp::Ne);
            }
        };
        Some(cmp)
    }
}

/// The constant query texts of the tree's leaves (each element of an `==> ANY` array), for
/// planning's top-k test (`multi::nra_applies`); a text known only at execution is left out.
pub(crate) unsafe fn const_texts(b: &Built) -> Vec<String> {
    let mut out = Vec::new();
    for l in b.tree.leaves.iter().filter(|l| l.in_tree) {
        let Some(&e) = b.exprs.get(l.query as usize) else { continue };
        // SAFETY: the tree's own expressions.
        unsafe {
            if l.array {
                out.extend(const_text_array(e).unwrap_or_default());
            } else {
                out.extend(const_text(e));
            }
        }
    }
    out
}

unsafe fn const_text(n: *mut pg_sys::Node) -> Option<String> {
    // SAFETY: a Const of a text-like type.
    unsafe {
        let n = strip(n);
        if tag(n) != pg_sys::NodeTag::T_Const {
            return None;
        }
        let c = n.cast::<pg_sys::Const>();
        if (*c).constisnull || !matches!((*c).consttype, pg_sys::TEXTOID | pg_sys::VARCHAROID | pg_sys::UNKNOWNOID) {
            return None;
        }
        <&str as FromDatum>::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTOID).map(str::to_owned)
    }
}

unsafe fn const_text_array(n: *mut pg_sys::Node) -> Option<Vec<String>> {
    // SAFETY: a Const text[].
    unsafe {
        let n = strip(n);
        if tag(n) != pg_sys::NodeTag::T_Const {
            return None;
        }
        let c = n.cast::<pg_sys::Const>();
        if (*c).constisnull || (*c).consttype != pg_sys::TEXTARRAYOID {
            return None;
        }
        let a = pgrx::Array::<&str>::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTARRAYOID)?;
        a.iter().map(|e| e.map(str::to_owned)).collect()
    }
}

unsafe fn make_text_const(s: &str) -> *mut pg_sys::Node {
    // SAFETY: a palloc'd Const of a text datum.
    unsafe { pg_sys::makeConst(pg_sys::TEXTOID, -1, pg_sys::DEFAULT_COLLATION_OID, -1, s.into_datum().unwrap(), false, false).cast() }
}

unsafe fn make_bool_const(b: bool) -> *mut pg_sys::Node {
    // SAFETY: as above.
    unsafe { pg_sys::makeBoolConst(b, false) }
}

/// An expression as SQL text, for EXPLAIN and the planner warnings.
pub(crate) unsafe fn deparse(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, n: *mut pg_sys::Node) -> String {
    // A PARAM_EXEC (an outer query's value) is printed by ruleutils from the plan that sets it,
    // and at planning there is none (it reads a NULL plan): printed as $n, an external one.
    #[pg_guard]
    unsafe extern "C-unwind" fn exec_params_as_extern(node: *mut pg_sys::Node, cx: *mut std::ffi::c_void) -> *mut pg_sys::Node {
        // SAFETY: the mutator protocol over a planner expression.
        unsafe {
            if !node.is_null() && tag(node) == pg_sys::NodeTag::T_Param && (*node.cast::<pg_sys::Param>()).paramkind == pg_sys::ParamKind::PARAM_EXEC {
                let p = pg_sys::copyObjectImpl(node.cast()).cast::<pg_sys::Param>();
                (*p).paramkind = pg_sys::ParamKind::PARAM_EXTERN;
                return p.cast();
            }
            pg_sys::expression_tree_mutator_impl(node, Some(exec_params_as_extern), cx)
        }
    }
    // SAFETY: deparse_expression of a copy. One relation's Vars alone: over that relation as the
    // only range table entry (a pulled-up subquery leaves it at another index), unprefixed. A
    // parameterized scan's clauses hold other relations' Vars: over the query's whole range table,
    // each named by its own entry, columns prefixed with their relation (that context builds a
    // names hash table, which the one-relation case doesn't need).
    unsafe {
        let n = exec_params_as_extern(n, std::ptr::null_mut());
        let others = pg_sys::bms_del_member(pg_sys::pull_varnos(root, n), (*rel).relid as i32);
        if others.is_null() {
            if (*rel).relid != 1 {
                pg_sys::ChangeVarNodes(n, (*rel).relid as i32, 1, 0);
            }
            let rte = *(*root).simple_rte_array.add((*rel).relid as usize);
            let cx = pg_sys::deparse_context_for(pg_sys::get_rel_name((*rte).relid), (*rte).relid);
            let s = pg_sys::deparse_expression(n, cx, false, false);
            return std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned();
        }
        let rtable = (*(*root).parse).rtable;
        let mut all: *mut pg_sys::Bitmapset = std::ptr::null_mut();
        for i in 1..=PgList::<pg_sys::Node>::from_pg(rtable).len() {
            all = pg_sys::bms_add_member(all, i as i32);
        }
        let names = pg_sys::select_rtable_names_for_explain(rtable, all);
        let stmt = pg_sys::palloc0(std::mem::size_of::<pg_sys::PlannedStmt>()).cast::<pg_sys::PlannedStmt>();
        (*stmt).type_ = pg_sys::NodeTag::T_PlannedStmt;
        (*stmt).rtable = rtable;
        let cx = pg_sys::deparse_context_for_plan_tree(stmt, names);
        let s = pg_sys::deparse_expression(n, cx, true, false);
        std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
    }
}

/// Whether a `#>>` path is object keys alone: non-empty, and no element `#>>` would read as an
/// array subscript (an integer as `strtoint` takes it: optional spaces and sign, then digits).
fn object_keys_only(path: &[String]) -> bool {
    let subscript = |k: &str| {
        let t = k.trim_start();
        let t = t.strip_prefix(['+', '-']).unwrap_or(t);
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
    };
    !path.is_empty() && !path.iter().any(|k| subscript(k))
}

/// Where a `==>` on a document binds in one index.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum KeyBind {
    /// A text key (0-based) holding the whole document.
    Text(usize),
    /// A jsonb key (0-based) holding the column the document reads, and the path it reads.
    Path(usize, Vec<String>),
}

/// Where a `==>` on `doc` binds in an index whose keys' opclass input types are `opcintype`
/// (`holds(n, k)`: key `k` is `n`): the first text key holding the whole document, else the
/// first jsonb key holding the column `doc` reads as a path. A keyword or typed key holds no
/// document. The one rule of the scan's targets, the planner's settings check, join binding,
/// costing and the highlight (fixes-fr2 finding 1), so none answers from a key another doesn't.
pub(crate) unsafe fn bind_key(opcintype: &[pg_sys::Oid], holds: impl Fn(*mut pg_sys::Node, usize) -> bool, doc: *mut pg_sys::Node) -> Option<KeyBind> {
    // SAFETY: nodes read by their tags.
    unsafe {
        let doc = strip(doc);
        let text = (0..opcintype.len()).find(|&k| matches!(opcintype[k], pg_sys::TEXTOID | pg_sys::TEXTARRAYOID) && holds(doc, k));
        match text {
            Some(k) => Some(KeyBind::Text(k)),
            None => json_key_path(opcintype, holds, doc).map(|(k, p)| KeyBind::Path(k, p)),
        }
    }
}

/// The first jsonb key (0-based) holding the column `n` reads as a path, and the path: `->>` or
/// `#>>` with constant object keys over `->`s with constant keys over that key, nothing else (an
/// expression over a column is not that column).
unsafe fn json_key_path(opcintype: &[pg_sys::Oid], holds: impl Fn(*mut pg_sys::Node, usize) -> bool, n: *mut pg_sys::Node) -> Option<(usize, Vec<String>)> {
    // SAFETY: nodes read by their tags.
    unsafe {
        let n = strip(n);
        if tag(n) != pg_sys::NodeTag::T_OpExpr {
            return None;
        }
        let (mut cur, key) = args2(n)?;
        let mut path = match pg_sys::get_opcode((*n.cast::<pg_sys::OpExpr>()).opno).to_u32() {
            pg_sys::F_JSONB_OBJECT_FIELD_TEXT => vec![const_text(key)?],
            pg_sys::F_JSONB_EXTRACT_PATH_TEXT => const_text_array(key).filter(|k| object_keys_only(k))?,
            _ => return None,
        };
        loop {
            cur = strip(cur);
            if let Some(k) = (0..opcintype.len()).find(|&k| opcintype[k] == pg_sys::JSONBOID && holds(cur, k)) {
                return Some((k, path));
            }
            if tag(cur) != pg_sys::NodeTag::T_OpExpr || pg_sys::get_opcode((*cur.cast::<pg_sys::OpExpr>()).opno).to_u32() != pg_sys::F_JSONB_OBJECT_FIELD {
                return None;
            }
            let (l, k) = args2(cur)?;
            path.insert(0, const_text(k)?);
            cur = l;
        }
    }
}

/// The planner's key opclass input types of `index`.
unsafe fn key_types<'a>(index: *mut pg_sys::IndexOptInfo) -> &'a [pg_sys::Oid] {
    // SAFETY: the planner's index info: one opclass input type per key column.
    unsafe { std::slice::from_raw_parts((*index).opcintype, (*index).nkeycolumns as usize) }
}

/// `bind_key` over the planner's `index`.
pub(crate) unsafe fn bind_on(index: *mut pg_sys::IndexOptInfo, doc: *mut pg_sys::Node) -> Option<KeyBind> {
    // SAFETY: the planner's index info and expressions of its relation.
    unsafe { bind_key(key_types(index), |n, k| pg_sys::match_index_to_operand(n, k as i32, index), doc) }
}

/// Whether `left` (a `==>`'s left side) binds in `index` (`bind_on`).
pub(crate) unsafe fn leaf_matches(index: *mut pg_sys::IndexOptInfo, left: *mut pg_sys::Node) -> bool {
    // SAFETY: as `bind_on`.
    unsafe { bind_on(index, left).is_some() }
}

/// The covered column `n` is, resolved as filters resolve it (`Ctx::covered`): for the aggregate
/// scan's keys and arguments (plan revision A2, B7).
pub(crate) unsafe fn covered_column(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, n: *mut pg_sys::Node) -> Result<Col, Rule> {
    let out = Built { tree: Tree { pred: PlanPred::True, leaves: Vec::new(), residuals: Vec::new(), implied: Vec::new() }, exprs: Vec::new(), leaf_exprs: Vec::new(), residual_nodes: Vec::new() };
    let cx = Ctx { root, rel, index, desc, others: &[], ops: MatchOps([pg_sys::InvalidOid; 2]), out, filter: false, tie_depth: 0, level: 0, outputs: Vec::new() };
    // SAFETY: the planner's structures and an expression of `rel`.
    unsafe { cx.covered(n) }
}

/// Builds `rel`'s tree from its restrictions, for `index` whose descriptor is `desc`.
/// `extra`: a parameterized path's join clauses (`ppi_clauses`), whose `match_bound` calls on
/// `index` are leaves whose query text is the outer row's (never implied).
pub(crate) unsafe fn build(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, ops: MatchOps, extra: &[*mut pg_sys::RestrictInfo]) -> Built {
    // SAFETY: as `build_cover`'s.
    unsafe { build_cover(root, rel, index, desc, &[], ops, extra) }
}

/// `build` over a cover of indexes (leaves on several indexes, Tasks 16-17): each `==>` is a leaf
/// of the first of `index`, `others` that holds its column.
pub(crate) unsafe fn build_cover(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, others: &[(*mut pg_sys::IndexOptInfo, &Descriptor)], ops: MatchOps, extra: &[*mut pg_sys::RestrictInfo]) -> Built {
    let mut cx = Ctx { root, rel, index, desc, others, ops, filter: false, tie_depth: 0, level: 0, outputs: Vec::new(), out: Built { tree: Tree { pred: PlanPred::True, leaves: Vec::new(), residuals: Vec::new(), implied: Vec::new() }, exprs: Vec::new(), leaf_exprs: Vec::new(), residual_nodes: Vec::new() } };
    // SAFETY: the planner's restrictions for this relation.
    unsafe {
        let security = (*root).qual_security_level;
        let mut top = Vec::new();
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).ptrs() {
            let clause = (*r).clause.cast::<pg_sys::Node>();
            cx.level = (*r).security_level;
            if security > 0 && (*r).security_level < security {
                cx.register_nested_leaves(clause);
                top.push(cx.residual(clause, Rule::SecurityQual));
                continue;
            }
            let p = cx.walk(clause);
            // an implied leaf leaves the quals and is answered first, before a lower-level policy
            // qual (EvalPlanQual's recheck evaluates it on the new version): Postgres's own rule
            // for an index qual, promoted only when no policy qual comes first or it can't leak
            match p {
                PlanPred::Leaf(i) if pg_sys::restriction_is_securely_promotable(r, rel) => cx.out.tree.implied.push(i),
                _ => {}
            }
            top.push(p);
        }
        for &r in extra {
            cx.level = (*r).security_level;
            top.push(cx.walk((*r).clause.cast()));
        }
        cx.out.tree.pred = PlanPred::And(top);
    }
    // the leaves nested in residuals count too
    if cx.out.tree.leaves.len() > MAX_LEAVES {
        too_many_leaves(cx.out.tree.leaves.len());
    }
    cx.out
}

/// An aggregate's `FILTER` clause as a tree over `tree`'s leaves and `exprs` (its own leaves and
/// values appended to them); Err with the rule of a residual in it (no heap qual runs for it).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn build_filter(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, ops: MatchOps, clause: *mut pg_sys::Node, tree: &mut Tree, exprs: &mut Vec<*mut pg_sys::Node>) -> Result<PlanPred, Rule> {
    let empty = Tree { pred: PlanPred::True, leaves: Vec::new(), residuals: Vec::new(), implied: Vec::new() };
    // (by leaf number, and `tree` has leaves already)
    let leaf_exprs = vec![std::ptr::null_mut(); tree.leaves.len()];
    let out = Built { tree: std::mem::replace(tree, empty), exprs: std::mem::take(exprs), leaf_exprs, residual_nodes: Vec::new() };
    let mut cx = Ctx { root, rel, index, desc, others: &[], ops, out, filter: true, tie_depth: 0, level: 0, outputs: Vec::new() };
    // SAFETY: a planner expression of `rel`.
    let p = unsafe { cx.walk(clause) };
    (*tree, *exprs) = (cx.out.tree, cx.out.exprs);
    fn residual(p: &PlanPred) -> Option<Rule> {
        match p {
            PlanPred::Residual { rule, .. } => Some(*rule),
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().find_map(residual),
            PlanPred::Not(c) => residual(c),
            _ => None,
        }
    }
    match residual(&p) {
        Some(rule) => Err(rule),
        None => Ok(p),
    }
}

impl PlanPred {
    pub(crate) fn has_residual(&self) -> bool {
        match self {
            PlanPred::Residual { .. } => true,
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().any(PlanPred::has_residual),
            PlanPred::Not(p) => p.has_residual(),
            _ => false,
        }
    }

    /// Whether there is a `==>` in it, which only a bitbm25 scan answers.
    pub(crate) fn has_leaf(&self) -> bool {
        let mut leaves = Vec::new();
        collect_leaves(self, &mut leaves);
        !leaves.is_empty()
    }

    pub(crate) fn has_json_typed_filter(&self) -> bool {
        match self {
            PlanPred::Filter { json_typed, .. } => *json_typed,
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().any(PlanPred::has_json_typed_filter),
            PlanPred::Not(p) => p.has_json_typed_filter(),
            _ => false,
        }
    }

    /// The tree the engine evaluates (spec: "each residual subtree replaced by True"), with
    /// impure typed jsonb filters True and unknown leaves (NULL query text, path still absent)
    /// False, together with a NOT directly above them; AND drops True and OR drops False, nothing
    /// else simplified.
    pub(crate) fn candidate(&self, impure: &BTreeSet<u16>, unknown: &BTreeSet<u16>) -> PlanPred {
        self.candidate_with(impure, unknown, &BTreeSet::new(), &BTreeSet::new())
    }

    /// `candidate`, with `empty`: `==> ANY` leaves whose array is empty this execution, FALSE on
    /// every row (NULL fields too), so a NOT over one is TRUE.
    /// `null_elem`: `==> ANY` leaves whose array holds a NULL element this execution, whose NOT is
    /// never TRUE (the leaf is TRUE or UNKNOWN): `And(False, leaf)` (review C2).
    pub(crate) fn candidate_with(&self, impure: &BTreeSet<u16>, unknown: &BTreeSet<u16>, empty: &BTreeSet<u16>, null_elem: &BTreeSet<u16>) -> PlanPred {
        let is_empty = |p: &PlanPred| matches!(p, PlanPred::Leaf(i) if empty.contains(i));
        let is_null_elem = |p: &PlanPred| matches!(p, PlanPred::Leaf(i) if null_elem.contains(i));
        let atom_true = |p: &PlanPred| match p {
            PlanPred::Residual { .. } => true,
            PlanPred::Filter { col, json_typed: true, .. } => impure.contains(col),
            _ => false,
        };
        let atom_false = |p: &PlanPred| matches!(p, PlanPred::Leaf(i) | PlanPred::Absent(i) if unknown.contains(i));
        match self {
            p if atom_true(p) => PlanPred::True,
            p if atom_false(p) || is_empty(p) => PlanPred::False,
            PlanPred::Not(p) if atom_true(p) || is_empty(p) => PlanPred::True,
            PlanPred::Not(p) if atom_false(p) => PlanPred::False,
            // never TRUE, but the leaf stays in place: it still reports its value and, TRUE, its
            // contributions (a TRUE leaf under a NOT scores, as the oracle's walk says)
            PlanPred::Not(p) if is_null_elem(p) => PlanPred::And(vec![PlanPred::False, (**p).clone()]),
            PlanPred::And(v) => {
                let kids: Vec<PlanPred> = v.iter().map(|c| c.candidate_with(impure, unknown, empty, null_elem)).filter(|c| *c != PlanPred::True).collect();
                if kids.iter().any(|c| *c == PlanPred::False) {
                    // still keep every leaf in the engine's tree, so each reports its value
                    PlanPred::And(kids)
                } else if kids.is_empty() {
                    PlanPred::True
                } else {
                    PlanPred::And(kids)
                }
            }
            PlanPred::Or(v) | PlanPred::DisMax(v) => {
                let kids: Vec<PlanPred> = v.iter().map(|c| c.candidate_with(impure, unknown, empty, null_elem)).filter(|c| *c != PlanPred::False).collect();
                match (kids.is_empty(), self) {
                    (true, _) => PlanPred::False,
                    (false, PlanPred::DisMax(_)) => PlanPred::DisMax(kids),
                    (false, _) => PlanPred::Or(kids),
                }
            }
            other => other.clone(),
        }
    }

    /// Whether the tree can exclude any row: a leaf, filter or False narrows; True doesn't; AND
    /// narrows if any child does, OR if all do.
    pub(crate) fn narrows(&self) -> bool {
        match self {
            PlanPred::True | PlanPred::Residual { .. } => false,
            PlanPred::And(v) => v.iter().any(PlanPred::narrows),
            PlanPred::Or(v) | PlanPred::DisMax(v) => !v.is_empty() && v.iter().all(PlanPred::narrows),
            _ => true,
        }
    }
}

impl Tree {
    /// `admits_every_row` on an index that holds every row or not (`holds`): on one that doesn't
    /// (a text-only index skips rows whose fields are all NULL), a NOT over an `==> ANY` leaf whose
    /// array isn't a non-empty constant may be TRUE on rows the index lacks (an empty array makes
    /// it TRUE everywhere), so it counts as admitting every row there (spec "`==> ANY (..)`").
    pub(crate) fn admits_every_row_given(&self, holds: bool) -> bool {
        fn loose(p: &PlanPred, t: &Tree) -> PlanPred {
            match p {
                PlanPred::Not(c) if matches!(**c, PlanPred::Leaf(i) if t.leaves[i as usize].array && !t.leaves[i as usize].nonempty_const) => PlanPred::True,
                PlanPred::And(v) => PlanPred::And(v.iter().map(|c| loose(c, t)).collect()),
                PlanPred::Or(v) => PlanPred::Or(v.iter().map(|c| loose(c, t)).collect()),
                PlanPred::DisMax(v) => PlanPred::DisMax(v.iter().map(|c| loose(c, t)).collect()),
                other => other.clone(),
            }
        }
        self.admits_every_row() || (!holds && !loose(&self.pred.candidate(&BTreeSet::new(), &BTreeSet::new()), self).narrows())
    }

    /// Whether the index part admits every row (then only the matcher scan answers).
    pub(crate) fn admits_every_row(&self) -> bool {
        let absent: BTreeSet<u16> = BTreeSet::new();
        !self.pred.candidate(&BTreeSet::new(), &absent).narrows()
    }

    pub(crate) fn has_leaf(&self) -> bool {
        !self.leaves.is_empty()
    }

    /// Leaves on several indexes (Tasks 16-17): source `k`'s tree in the matcher, each of its
    /// leaves beside `True` (every row comes back with each leaf's value and contributions; the
    /// scan's quals decide, `multi_score` replays the score over the whole tree).
    pub(crate) fn source_pred(&self, k: u8) -> PlanPred {
        fn visit(p: &PlanPred, t: &Tree, k: u8, out: &mut Vec<PlanPred>) {
            match p {
                PlanPred::Leaf(i) | PlanPred::Absent(i) if t.leaves[*i as usize].source == k => out.push(p.clone()),
                PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| visit(c, t, k, out)),
                PlanPred::Not(c) => visit(c, t, k, out),
                _ => {}
            }
        }
        let mut out = Vec::new();
        visit(&self.pred, self, k, &mut out);
        out.push(PlanPred::True);
        PlanPred::Or(out)
    }

    /// The oracle's score walk (`bitbm25::oracle`) over this tree, for a row whose leaves the
    /// matcher's sources answered (`truths`, `contributions` by leaf): each TRUE leaf's
    /// contributions into one f64 in order; AND, OR and NOT recurse; a dis-max adds its best child
    /// that holds a TRUE leaf, each scored apart.
    pub(crate) fn multi_score(&self, truths: &[Option<bitbm25::Truth>], contributions: &[Vec<f64>]) -> f32 {
        let true_at = |i: u16| truths.get(i as usize).copied().flatten() == Some(bitbm25::Truth::True);
        fn holds(p: &PlanPred, true_at: &dyn Fn(u16) -> bool) -> bool {
            match p {
                PlanPred::Leaf(i) | PlanPred::Absent(i) => true_at(*i),
                PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().any(|c| holds(c, true_at)),
                PlanPred::Not(c) => holds(c, true_at),
                _ => false,
            }
        }
        fn walk(p: &PlanPred, true_at: &dyn Fn(u16) -> bool, contributions: &[Vec<f64>], acc: &mut f64) {
            match p {
                PlanPred::Leaf(i) | PlanPred::Absent(i) if true_at(*i) => contributions.get(*i as usize).into_iter().flatten().for_each(|x| *acc += x),
                PlanPred::And(v) | PlanPred::Or(v) => v.iter().for_each(|c| walk(c, true_at, contributions, acc)),
                PlanPred::Not(c) => walk(c, true_at, contributions, acc),
                PlanPred::DisMax(v) => {
                    let best = v
                        .iter()
                        .filter(|c| holds(c, true_at))
                        .map(|c| {
                            let mut a = 0.0;
                            walk(c, true_at, contributions, &mut a);
                            a
                        })
                        .reduce(|x, y| if y > x { y } else { x });
                    if let Some(b) = best {
                        *acc += b;
                    }
                }
                _ => {}
            }
        }
        let mut acc = 0.0;
        walk(&self.pred, &true_at, contributions, &mut acc);
        acc as f32
    }

    /// Each leaf's index among the engine Pred's leaves in depth-first order (the order of
    /// `Cursor::leaves()`), for the candidate `cand`; None for leaves not in it.
    pub(crate) fn engine_leaf_indexes(&self, cand: &PlanPred) -> Vec<Option<usize>> {
        let mut order = Vec::new();
        fn visit(p: &PlanPred, order: &mut Vec<u16>) {
            match p {
                PlanPred::Leaf(i) | PlanPred::Absent(i) => order.push(*i),
                PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| visit(c, order)),
                PlanPred::Not(c) => visit(c, order),
                _ => {}
            }
        }
        visit(cand, &mut order);
        (0..self.leaves.len() as u16).map(|i| order.iter().position(|&o| o == i)).collect()
    }

    /// The tree as bytes, for one `bytea` Const in the plan (copyObject-able, survives plan
    /// caching and parallel workers).
    pub(crate) fn encode(&self) -> Vec<u8> {
        fn pred(o: &mut Vec<u8>, p: &PlanPred) {
            match p {
                PlanPred::And(v) | PlanPred::Or(v) => {
                    o.push(if matches!(p, PlanPred::And(_)) { 1 } else { 2 });
                    o.extend_from_slice(&n16(v.len(), "plan items").to_le_bytes());
                    v.iter().for_each(|c| pred(o, c));
                }
                PlanPred::Not(c) => {
                    o.push(3);
                    pred(o, c)
                }
                PlanPred::DisMax(v) => {
                    o.push(10);
                    o.extend_from_slice(&n16(v.len(), "plan items").to_le_bytes());
                    v.iter().for_each(|c| pred(o, c));
                }
                PlanPred::Leaf(i) | PlanPred::Absent(i) => {
                    o.push(if matches!(p, PlanPred::Leaf(_)) { 4 } else { 5 });
                    o.extend_from_slice(&i.to_le_bytes())
                }
                PlanPred::Filter { kind, col, arg, json_typed, src } => {
                    o.push(6);
                    let (k, sub) = match kind {
                        FilterKind::Cmp(c) => (0, *c as u8),
                        FilterKind::In => (1, 0),
                        FilterKind::Prefix => (2, 0),
                        FilterKind::IsNull => (3, 0),
                        FilterKind::Range(r) => (4, *r as u8),
                        FilterKind::All(c) => (5, *c as u8),
                        FilterKind::Array(a) => (6, *a as u8),
                        FilterKind::Bound { upper, op } => (7, *op as u8 | (*upper as u8) << 4),
                        FilterKind::Test(t) => (8, *t as u8),
                    };
                    o.extend_from_slice(&[k, sub, *json_typed as u8, *src]);
                    o.extend_from_slice(&col.to_le_bytes());
                    o.extend_from_slice(&arg.to_le_bytes());
                }
                PlanPred::Residual { clause, rule } => {
                    o.push(7);
                    o.extend_from_slice(&clause.to_le_bytes());
                    o.push(*rule as u8)
                }
                PlanPred::True => o.push(8),
                PlanPred::False => o.push(9),
            }
        }
        let mut o = Vec::new();
        pred(&mut o, &self.pred);
        o.extend_from_slice(&n16(self.leaves.len(), "plan items").to_le_bytes());
        for l in &self.leaves {
            match &l.target {
                LeafTarget::Field(f) => {
                    o.push(0);
                    o.extend_from_slice(&f.to_le_bytes())
                }
                LeafTarget::Path(c, p) => {
                    o.push(1);
                    o.extend_from_slice(&c.to_le_bytes());
                    o.extend_from_slice(&n16(p.len(), "plan items").to_le_bytes());
                    for k in p {
                        o.extend_from_slice(&(k.len() as u32).to_le_bytes());
                        o.extend_from_slice(k.as_bytes());
                    }
                }
            }
            o.extend_from_slice(&l.query.to_le_bytes());
            o.extend_from_slice(&l.key.to_le_bytes());
            o.push(l.in_tree as u8 | (l.array as u8) << 1 | (l.nonempty_const as u8) << 2);
            o.push(l.source);
            o.extend_from_slice(&l.weight.to_bits().to_le_bytes());
            o.extend_from_slice(&l.copy_of.map_or(u16::MAX, |c| c).to_le_bytes());
            o.push(l.tie.len() as u8);
            for &(te, tside) in &l.tie {
                o.extend_from_slice(&te.to_le_bytes());
                o.push(tside as u8);
            }
        }
        o.extend_from_slice(&n16(self.residuals.len(), "plan items").to_le_bytes());
        for r in &self.residuals {
            o.extend_from_slice(&(r.len() as u32).to_le_bytes());
            o.extend_from_slice(r.as_bytes());
        }
        o.extend_from_slice(&n16(self.implied.len(), "plan items").to_le_bytes());
        for i in &self.implied {
            o.extend_from_slice(&i.to_le_bytes());
        }
        o
    }

    pub(crate) fn decode(b: &[u8]) -> Tree {
        struct R<'a>(&'a [u8]);
        impl R<'_> {
            fn take(&mut self, n: usize) -> &[u8] {
                let (h, t) = self.0.split_at(n);
                self.0 = t;
                h
            }
            fn u8(&mut self) -> u8 {
                self.take(1)[0]
            }
            fn u16(&mut self) -> u16 {
                u16::from_le_bytes(self.take(2).try_into().unwrap())
            }
            fn i16(&mut self) -> i16 {
                i16::from_le_bytes(self.take(2).try_into().unwrap())
            }
            fn str(&mut self) -> String {
                let n = u32::from_le_bytes(self.take(4).try_into().unwrap()) as usize;
                String::from_utf8_lossy(self.take(n)).into_owned()
            }
        }
        fn p(r: &mut R) -> PlanPred {
            let t = r.u8();
            match t {
                1 | 2 => {
                    let n = r.u16();
                    let v = (0..n).map(|_| p(r)).collect();
                    if t == 1 { PlanPred::And(v) } else { PlanPred::Or(v) }
                }
                3 => PlanPred::Not(Box::new(p(r))),
                10 => {
                    let n = r.u16();
                    PlanPred::DisMax((0..n).map(|_| p(r)).collect())
                }
                4 => PlanPred::Leaf(r.u16()),
                5 => PlanPred::Absent(r.u16()),
                6 => {
                    let (k, sub, json_typed) = (r.u8(), r.u8(), r.u8() != 0);
                    let cmp = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
                    let rng = [RangeOp::Overlaps, RangeOp::Contains, RangeOp::ContainedBy, RangeOp::Left, RangeOp::Right, RangeOp::NotRight, RangeOp::NotLeft, RangeOp::Adjacent];
                    let kind = match k {
                        0 => FilterKind::Cmp(cmp[sub as usize]),
                        1 => FilterKind::In,
                        2 => FilterKind::Prefix,
                        3 => FilterKind::IsNull,
                        4 => FilterKind::Range(rng[sub as usize]),
                        5 => FilterKind::All(cmp[sub as usize]),
                        6 => FilterKind::Array([ArrayOp::Contains, ArrayOp::ContainedBy, ArrayOp::Equals][sub as usize]),
                        7 => FilterKind::Bound { upper: sub & 0x10 != 0, op: cmp[(sub & 0xf) as usize] },
                        _ => FilterKind::Test([RangeTest::IsEmpty, RangeTest::LowerInf, RangeTest::UpperInf][sub as usize]),
                    };
                    let src = r.u8();
                    let (col, arg) = (r.u16(), r.u16());
                    PlanPred::Filter { kind, col, arg, json_typed, src }
                }
                7 => PlanPred::Residual { clause: r.u16(), rule: Rule::from_u8(r.u8()) },
                8 => PlanPred::True,
                _ => PlanPred::False,
            }
        }
        let mut r = R(b);
        let pred = p(&mut r);
        let leaves = (0..r.u16())
            .map(|_| {
                let target = if r.u8() == 0 {
                    LeafTarget::Field(r.u16())
                } else {
                    let c = r.i16();
                    let n = r.u16();
                    LeafTarget::Path(c, (0..n).map(|_| r.str()).collect())
                };
                let (query, key, flags, source) = (r.u16(), r.u16(), r.u8(), r.u8());
                let weight = f32::from_bits(u32::from_le_bytes(r.take(4).try_into().unwrap()));
                let copy_of = Some(r.u16()).filter(|&c| c != u16::MAX);
                let nt = r.u8();
                let tie = (0..nt)
                    .map(|_| {
                        let te = r.u16();
                        (te, r.u8() != 0)
                    })
                    .collect();
                LeafEntry { target, query, key, in_tree: flags & 1 != 0, weight, copy_of, tie, array: flags & 2 != 0, nonempty_const: flags & 4 != 0, source }
            })
            .collect();
        let residuals = (0..r.u16()).map(|_| r.str()).collect();
        let implied = (0..r.u16()).map(|_| r.u16()).collect();
        Tree { pred, leaves, residuals, implied }
    }

    /// The tree as text, for EXPLAIN and tests: leaves as `field ==> $q`, filters by column.
    pub(crate) fn display(&self) -> String {
        fn d(t: &Tree, p: &PlanPred) -> String {
            match p {
                PlanPred::And(v) => format!("And({})", v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(", ")),
                PlanPred::Or(v) => format!("Or({})", v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(", ")),
                PlanPred::DisMax(v) => format!("DisMax({})", v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(", ")),
                PlanPred::Not(c) => format!("Not({})", d(t, c)),
                PlanPred::Leaf(i) => format!("Leaf {i}"),
                PlanPred::Absent(i) => format!("Absent {i}"),
                PlanPred::Filter { kind, col, json_typed, src, .. } => format!("Filter {kind:?} col {col}{}{}", if *json_typed { " json" } else { "" }, if *src > 0 { format!(" src {src}") } else { String::new() }),
                PlanPred::Residual { rule, .. } => format!("Residual({rule:?})"),
                PlanPred::True => "True".into(),
                PlanPred::False => "False".into(),
            }
        }
        d(self, &self.pred)
    }
}

/// The top-level filters (the root's children if it is an AND, else the root) on
/// `partition_by`'s key columns whose values are constants at planning, as the engine's: what
/// the planner's estimate prunes segments by (spec §5), as a search skips them by its top-level
/// filters. Empty without the option.
pub(crate) unsafe fn key_filters(root: *mut pg_sys::PlannerInfo, tree: &Tree, exprs: &[*mut pg_sys::Node], desc: &Descriptor) -> Vec<bitbm25::Filter> {
    if desc.base.partition_by.is_empty() {
        return Vec::new();
    }
    let keys = desc.key_columns();
    let top = match &tree.pred {
        PlanPred::And(v) => v.as_slice(),
        p => std::slice::from_ref(p),
    };
    let mut values = vec![None; exprs.len()];
    let mut out = Vec::new();
    for f in top {
        let PlanPred::Filter { kind, col, arg, json_typed: false, src: 0 } = f else { continue };
        if !keys.contains(&(*col as usize)) {
            continue;
        }
        if !matches!(kind, FilterKind::IsNull | FilterKind::Test(_)) {
            let Some(&e) = exprs.get(*arg as usize) else { continue };
            // SAFETY: a planner expression of this query.
            let c = unsafe { pg_sys::estimate_expression_value(root, e) };
            // SAFETY: a node, read by its tag.
            if unsafe { (*c).type_ } != pg_sys::NodeTag::T_Const {
                continue;
            }
            let c = c.cast::<pg_sys::Const>();
            // SAFETY: a Const node.
            values[*arg as usize] = unsafe { (!(*c).constisnull).then(|| ((*c).constvalue, (*c).consttype)) };
        }
        let inp = Inputs { values: &values, desc, field_of: &|_| None, fields: &[] };
        if let Some(Pred::Filter(f)) = filter(f, &inp) {
            out.push(f);
        }
    }
    out
}

/// What `to_engine` needs from the scan: each custom_exprs value evaluated at scan start (None
/// for NULL), with its type, how to resolve a leaf's field, and the schema's fields.
pub(crate) struct Inputs<'a> {
    pub(crate) values: &'a [Option<(pg_sys::Datum, pg_sys::Oid)>],
    pub(crate) desc: &'a Descriptor,
    pub(crate) field_of: &'a dyn Fn(&LeafTarget) -> Option<u16>,
    pub(crate) fields: &'a [bitbm25::FieldSpec],
}

/// The engine's `Pred` for candidate `cand`: leaves parsed as TINQL for their field
/// from evaluated query texts, filters with their evaluated values converted to the column's
/// kind. A filter whose value can't be represented exactly (a numeric not exact at the column's
/// scale) becomes True, with a NOT directly above it: Postgres decides it from the heap.
pub(crate) fn to_engine(cand: &PlanPred, tree: &Tree, inp: &Inputs) -> std::io::Result<Pred> {
    Ok(match cand {
        PlanPred::And(v) => Pred::And(v.iter().map(|c| to_engine(c, tree, inp)).collect::<Result<_, _>>()?),
        PlanPred::Or(v) => Pred::Or(v.iter().map(|c| to_engine(c, tree, inp)).collect::<Result<_, _>>()?),
        PlanPred::DisMax(v) => Pred::DisMax(v.iter().map(|c| to_engine(c, tree, inp)).collect::<Result<_, _>>()?),
        PlanPred::Not(c) => match &**c {
            PlanPred::Filter { .. } => match filter(c, inp) {
                Some(f) => Pred::Not(Box::new(f)),
                None => Pred::True,
            },
            other => Pred::Not(Box::new(to_engine(other, tree, inp)?)),
        },
        PlanPred::Leaf(i) | PlanPred::Absent(i) => {
            let l = &tree.leaves[*i as usize];
            let field = (inp.field_of)(&l.target).expect("a resolved leaf");
            let (query, weight) = if l.array {
                // the OR of the non-NULL elements, one leaf (its weighting BM25)
                let elems = match inp.values[l.query as usize] {
                    // SAFETY: an evaluated text[] datum.
                    Some((d, _)) => unsafe { crate::row::text_array(d) },
                    None => Vec::new(),
                };
                let kids = elems.iter().map(|e| crate::tinql::parse_element(&inp.fields[field as usize], e)).collect::<std::io::Result<Vec<_>>>()?;
                (bitbm25::Query::Or(kids), bitbm25::Weighting::Bm25)
            } else {
                let text = match inp.values[l.query as usize] {
                    // SAFETY: an evaluated text datum.
                    Some((d, _)) => unsafe { <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID) }.unwrap_or(""),
                    None => "",
                };
                crate::tinql::parse(&inp.fields[field as usize], text)?
            };
            // a dis-max tie-breaker's side: its factor, known at planning or evaluated now
            let mut w = l.weight;
            for &(e, one_minus) in &l.tie {
                // SAFETY: an evaluated real datum.
                let t = inp.values[e as usize].and_then(|(d, _)| unsafe { f32::from_polymorphic_datum(d, false, pg_sys::FLOAT4OID) });
                let t = match t {
                    Some(t) if (0.0..=1.0).contains(&t) => t,
                    other => tie_out_of_range(other),
                };
                w *= if one_minus { 1.0 - t } else { t };
            }
            match (w, weight) {
                (w, weight) if w == 1.0 => Pred::Leaf { field, query, weight },
                (w, bitbm25::Weighting::Constant(c)) => Pred::Leaf { field, query, weight: bitbm25::Weighting::Constant(c * w) },
                (w, weight) => Pred::Leaf { field, query: bitbm25::Query::Boost(Box::new(query), w), weight },
            }
        }
        f @ PlanPred::Filter { .. } => filter(f, inp).unwrap_or(Pred::True),
        PlanPred::Residual { .. } | PlanPred::True => Pred::True,
        PlanPred::False => Pred::Not(Box::new(Pred::True)),
    })
}

/// A filter as the engine's, or None when its value can't be represented exactly.
fn filter(f: &PlanPred, inp: &Inputs) -> Option<Pred> {
    let PlanPred::Filter { kind, col, arg, .. } = f else { return None };
    let k = inp.desc.column_kind(*col);
    let multi = inp.desc.base.columns.get(*col as usize).is_some_and(|c| c.multi);
    let input = |arg: u16| inp.values.get(arg as usize).copied().flatten();
    // a value of the column's kind (an element's, for an array column), NULL as Null
    let scalar = |k: &ColumnKind| match input(*arg) {
        // SAFETY: an evaluated datum of the type recorded with it.
        Some((d, t)) => unsafe { crate::row::value_exact(d, t, k) },
        None => Some(Value::Null),
    };
    // SAFETY: evaluated datums of the types recorded with them.
    let f = unsafe {
        match kind {
            FilterKind::IsNull => Filter::IsNull(*col),
            FilterKind::Cmp(op) => Filter::Cmp { col: *col, op: *op, value: scalar(&k)? },
            FilterKind::All(op) => Filter::ArrayAll { col: *col, op: *op, value: scalar(&k)? },
            // `&&` on an array column: the constant's elements
            FilterKind::Range(RangeOp::Overlaps) if multi => Filter::RangeOp { col: *col, op: RangeOp::Overlaps, value: match input(*arg) {
                Some((d, _)) => Value::Multi(crate::row::array_values(d, &k)?.0.into()),
                None => Value::Null,
            } },
            FilterKind::Array(op) => {
                let values = match input(*arg) {
                    Some((d, _)) => match crate::row::array_values(d, &k)? {
                        // array_eq against another shape (more dimensions, a lower bound other
                        // than 1) is FALSE for every stored array: FALSE for a non-NULL row and
                        // UNKNOWN for a NULL one, as `@> '{NULL}'` is
                        (_, false) if *op == ArrayOp::Equals => return Some(Pred::Filter(Filter::ArrayOp { col: *col, op: ArrayOp::Contains, values: Some(vec![Value::Null]) })),
                        (vs, _) => Some(vs),
                    },
                    None => None,
                };
                Filter::ArrayOp { col: *col, op: *op, values }
            }
            FilterKind::Bound { upper, op } => {
                let ColumnKind::Range(inner) = &k else { return None };
                Filter::RangeBound { col: *col, upper: *upper, op: *op, value: scalar(inner)? }
            }
            FilterKind::Test(test) => Filter::RangeTest { col: *col, test: *test },
            FilterKind::Range(op) => {
                let ColumnKind::Range(inner) = &k else { return None };
                let value = match input(*arg) {
                    Some((d, t)) if pg_sys::type_is_range(t) => crate::row::value_exact(d, t, &k)?,
                    Some((d, t)) => crate::row::value_exact(d, t, inner)?,
                    None => Value::Null,
                };
                Filter::RangeOp { col: *col, op: *op, value }
            }
            FilterKind::Prefix => {
                let (d, _) = input(*arg)?;
                let s = <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID).unwrap_or("");
                Filter::Prefix { col: *col, prefix: s.as_bytes().to_vec() }
            }
            FilterKind::In => Filter::In { col: *col, values: match input(*arg) {
                Some((d, _)) => crate::row::array_values(d, &k)?.0,
                None => Vec::new(),
            } },
        }
    };
    Some(Pred::Filter(f))
}
