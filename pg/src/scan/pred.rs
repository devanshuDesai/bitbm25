//! A table's restrictions as one tree (spec "The predicate plan"; plan Task 6): negation normal
//! form, `==>` leaves on the chosen index's fields, filters on its covered columns that meet the
//! frozen pushdown rules, and residuals for everything else. The tree keeps everything; the
//! engine's `Pred` is derived from it at execution with each residual replaced by `True`.

use std::collections::BTreeSet;

use bitbm25::{CmpOp, ColumnKind, Filter, Pred, RangeOp, Value, Weighting};
use pgrx::prelude::*;
use pgrx::PgList;

use crate::descriptor::Descriptor;
use crate::scan::MatchOps;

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
    JsonIsNull,
    Unrecognized,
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
            Rule::NumericConstantNotAtScale => "numeric constant not exact at the column's scale",
            Rule::MultiValuedColumn => "array column comparisons are not pushed down yet",
            Rule::NotOverResidual => "NOT over a restriction that isn't pushed down",
            Rule::OtherIndex => "==> on a column of another index",
            Rule::JsonIsNull => "IS NULL on a jsonb path (rows from before the path was discovered aren't in the index)",
            Rule::Unrecognized => "expression the index doesn't evaluate",
        }
    }

    fn from_u8(b: u8) -> Rule {
        use Rule::*;
        [UncoveredColumn, VolatileExpression, SubLink, SecurityQual, NonDefaultOperator, CrossTypeOperand, NondeterministicCollation, KeywordOrderNeedsCCollation, NumericJsonCast, NumericConstantNotAtScale, MultiValuedColumn, NotOverResidual, OtherIndex, JsonIsNull, Unrecognized]
            .get(b as usize - 1)
            .copied()
            .unwrap_or(Unrecognized)
    }
}

/// What a filter tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterKind {
    Cmp(CmpOp),
    In,
    Prefix,
    IsNull,
    Range(RangeOp),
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
    Filter { kind: FilterKind, col: u16, arg: u16, json_typed: bool },
    Residual { clause: u16, rule: Rule },
    True,
    False,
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
}

/// The context of a build.
struct Ctx<'a> {
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    index: *mut pg_sys::IndexOptInfo,
    desc: &'a Descriptor,
    ops: MatchOps,
    out: Built,
}

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    unsafe { (*n).type_ }
}

unsafe fn args2(n: *mut pg_sys::Node) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: an OpExpr's argument list.
    unsafe {
        let l = PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args);
        (l.len() == 2).then(|| (l.get_ptr(0).unwrap(), l.get_ptr(1).unwrap()))
    }
}

/// Strips binary-compatible relabeling (`varchar` read as `text`).
unsafe fn strip(mut n: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: a node.
    unsafe {
        while !n.is_null() && tag(n) == pg_sys::NodeTag::T_RelabelType {
            n = (*n.cast::<pg_sys::RelabelType>()).arg.cast();
        }
    }
    n
}

impl Ctx<'_> {
    fn expr(&mut self, n: *mut pg_sys::Node) -> u16 {
        self.out.exprs.push(n);
        (self.out.exprs.len() - 1) as u16
    }

    fn residual(&mut self, n: *mut pg_sys::Node, rule: Rule) -> PlanPred {
        // SAFETY: deparsing a planner expression for display.
        let text = unsafe { deparse(self.root, self.rel, n) };
        self.out.tree.residuals.push(text);
        PlanPred::Residual { clause: (self.out.tree.residuals.len() - 1) as u16, rule }
    }

    /// The index column (0-based) `n` is, if any.
    unsafe fn index_column(&self, n: *mut pg_sys::Node) -> Option<usize> {
        // SAFETY: the planner's index info.
        unsafe { (0..(*self.index).nkeycolumns as usize).find(|&c| pg_sys::match_index_to_operand(n, c as i32, self.index)) }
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

    /// A jsonb path expression on an indexed jsonb column: `col ->> 'k'`, `col #>> '{a,b}'`, or
    /// `col -> 'a' -> 'b' ->> 'c'` with constant keys. Returns (index column, path).
    unsafe fn json_path(&self, n: *mut pg_sys::Node) -> Option<(i16, Vec<String>)> {
        // SAFETY: planner nodes, read by their tags.
        unsafe {
            let n = strip(n);
            if tag(n) != pg_sys::NodeTag::T_OpExpr {
                return None;
            }
            let func = pg_sys::get_opcode((*n.cast::<pg_sys::OpExpr>()).opno);
            let (l, r) = args2(n)?;
            let keys: Vec<String> = match func.to_u32() {
                pg_sys::F_JSONB_OBJECT_FIELD_TEXT => vec![const_text(r)?],
                pg_sys::F_JSONB_EXTRACT_PATH_TEXT => const_text_array(r).filter(|k| object_keys_only(k))?,
                _ => return None,
            };
            let (col, mut prefix) = self.json_prefix(l)?;
            prefix.extend(keys);
            Some((col, prefix))
        }
    }

    /// `col` or `col -> 'a' -> 'b'` (object field, jsonb result) on an indexed jsonb column.
    unsafe fn json_prefix(&self, n: *mut pg_sys::Node) -> Option<(i16, Vec<String>)> {
        // SAFETY: as above.
        unsafe {
            let n = strip(n);
            if let Some(c) = self.index_column(n) {
                let col = c as i16 + 1;
                return self.desc.base.json_columns.contains(&col).then(|| (col, Vec::new()));
            }
            if tag(n) == pg_sys::NodeTag::T_OpExpr && pg_sys::get_opcode((*n.cast::<pg_sys::OpExpr>()).opno).to_u32() == pg_sys::F_JSONB_OBJECT_FIELD {
                let (l, r) = args2(n)?;
                let (col, mut p) = self.json_prefix(l)?;
                p.push(const_text(r)?);
                return Some((col, p));
            }
            None
        }
    }

    /// Classifies an atom (no AND/OR; a NOT only as the caller's).
    unsafe fn atom(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: planner nodes, read by their tags.
        unsafe {
            let n = strip(n);
            match tag(n) {
                pg_sys::NodeTag::T_OpExpr if self.ops.has((*n.cast::<pg_sys::OpExpr>()).opno) => self.leaf(n),
                pg_sys::NodeTag::T_OpExpr => self.op_filter(n),
                pg_sys::NodeTag::T_ScalarArrayOpExpr => self.in_filter(n),
                pg_sys::NodeTag::T_NullTest => self.null_test(n),
                pg_sys::NodeTag::T_Var => self.column_filter(n, FilterKind::Cmp(CmpOp::Eq), None, Some(true)),
                _ => {
                    self.register_nested_leaves(n);
                    self.residual(n, if pg_sys::contain_subplans(n) { Rule::SubLink } else { Rule::Unrecognized })
                }
            }
        }
    }

    /// `x ==> q`.
    unsafe fn leaf(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let Some((left, right)) = args2(n) else { return self.residual(n, Rule::Unrecognized) };
            if !pg_sys::pull_varnos(self.root, right).is_null() {
                crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "query text from another table is not supported yet")
                    .hint("Pass the query text as a constant or a parameter; joined query text arrives with the query-shape piece.")
                    .raise();
            }
            // a query that can differ per row: a residual whose ==> the scan tests per row
            if pg_sys::contain_volatile_functions(right) {
                self.register_nested_leaves(n);
                return self.residual(n, Rule::VolatileExpression);
            }
            if pg_sys::contain_subplans(right) {
                self.register_nested_leaves(n);
                return self.residual(n, Rule::SubLink);
            }
            let target = if let Some(c) = self.index_column(strip(left)) {
                match self.desc.base.fields.iter().position(|f| f.column == c as i16 + 1) {
                    Some(f) => LeafTarget::Field(f as u16),
                    None => return self.residual(n, Rule::OtherIndex),
                }
            } else if let Some((col, path)) = self.json_path(left) {
                LeafTarget::Path(col, path)
            } else {
                return self.residual(n, Rule::OtherIndex);
            };
            let absent = match &target {
                LeafTarget::Path(col, path) => !self.desc.paths.iter().any(|p| p.column == *col && &p.path == path),
                LeafTarget::Field(_) => false,
            };
            let (query, key) = (self.expr(right), self.expr(left));
            self.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: true });
            self.out.leaf_exprs.push(n);
            let i = (self.out.tree.leaves.len() - 1) as u16;
            if absent { PlanPred::Absent(i) } else { PlanPred::Leaf(i) }
        }
    }

    /// `==>`s inside a residual atom: registered with no place in the tree, so the qual rewrite
    /// can give them a per-row value (from the Matcher), and add no score.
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
                if tag(node) == pg_sys::NodeTag::T_OpExpr && cx.ops.has((*node.cast::<pg_sys::OpExpr>()).opno) {
                    if let Some((left, right)) = args2(node) {
                        let target = match cx.index_column(strip(left)).and_then(|c| cx.desc.base.fields.iter().position(|f| f.column == c as i16 + 1)) {
                            Some(f) => Some(LeafTarget::Field(f as u16)),
                            None => cx.json_path(left).map(|(c, p)| LeafTarget::Path(c, p)),
                        };
                        if let Some(target) = target {
                            let (query, key) = (cx.expr(right), cx.expr(left));
                            cx.out.tree.leaves.push(LeafEntry { target, query, key, in_tree: false });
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

    /// The covered column (engine column number and its kind, and whether it's a jsonb typed
    /// sub-column) that `n` is, if any; `cast` is the type a jsonb path is cast to.
    unsafe fn covered(&self, n: *mut pg_sys::Node) -> Result<(u16, ColumnKind, bool, pg_sys::Oid, pg_sys::Oid), Rule> {
        // SAFETY: as above.
        unsafe {
            let n = strip(n);
            if let Some(c) = self.index_column(n) {
                let col = c as i16 + 1;
                return match self.desc.base.columns.iter().position(|d| d.column == col) {
                    Some(j) => {
                        let d = &self.desc.base.columns[j];
                        if d.multi {
                            return Err(Rule::MultiValuedColumn);
                        }
                        // a keyword column compares with text's operators (varchar has none)
                        let ty = if d.kind == ColumnKind::Keyword { pg_sys::TEXTOID } else { d.pg_type };
                        Ok((j as u16, d.kind.clone(), false, ty, d.collation))
                    }
                    None => Err(Rule::UncoveredColumn),
                };
            }
            // jsonb: `col ->> 'k'` (keyword), or `(col ->> 'k')::int8|float8|bool` (typed)
            let (inner, cast) = if tag(n) == pg_sys::NodeTag::T_CoerceViaIO {
                ((*n.cast::<pg_sys::CoerceViaIO>()).arg.cast::<pg_sys::Node>(), Some((*n.cast::<pg_sys::CoerceViaIO>()).resulttype))
            } else {
                (n, None)
            };
            let Some((col, path)) = self.json_path(inner) else { return Err(Rule::UncoveredColumn) };
            let Some(at) = self.desc.paths.iter().position(|p| p.column == col && p.path == path) else { return Err(Rule::UncoveredColumn) };
            let (kind, ty) = match cast {
                None => (ColumnKind::Keyword, pg_sys::TEXTOID),
                Some(pg_sys::INT8OID) => (ColumnKind::Int, pg_sys::INT8OID),
                Some(pg_sys::FLOAT8OID) => (ColumnKind::Float, pg_sys::FLOAT8OID),
                Some(pg_sys::BOOLOID) => (ColumnKind::Bool, pg_sys::BOOLOID),
                Some(pg_sys::NUMERICOID) => return Err(Rule::NumericJsonCast),
                Some(_) => return Err(Rule::Unrecognized),
            };
            match self.desc.path_column(at, &kind) {
                Some(c) => Ok((c, kind, cast.is_some(), ty, pg_sys::exprCollation(inner))),
                None => Err(Rule::UncoveredColumn),
            }
        }
    }

    /// A comparison `col op value` (either side), `col LIKE 'p%'`, or a range operator.
    unsafe fn op_filter(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let Some((l, r)) = args2(n) else { return self.residual(n, Rule::Unrecognized) };
            let opno = (*n.cast::<pg_sys::OpExpr>()).opno;
            // the covered side, the value side, and the operator as if the column were on the left
            let (col_side, val_side, op) = if self.covered(l).is_ok() || self.covered(r).is_err() { (l, r, opno) } else { (r, l, pg_sys::get_commutator(opno)) };
            let (col, kind, json_typed, ty, collation) = match self.covered(col_side) {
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
            let range = match func {
                pg_sys::F_RANGE_OVERLAPS => Some(RangeOp::Overlaps),
                pg_sys::F_RANGE_CONTAINS | pg_sys::F_RANGE_CONTAINS_ELEM => Some(RangeOp::Contains),
                pg_sys::F_RANGE_CONTAINED_BY => Some(RangeOp::ContainedBy),
                _ => None,
            };
            if let Some(rop) = range {
                if !matches!(kind, ColumnKind::Range(_)) {
                    return self.residual(n, Rule::NonDefaultOperator);
                }
                // the value: a range of the column's type, or (for @>) an element of its subtype
                let vt = pg_sys::exprType(val_side);
                if vt != ty && !(rop == RangeOp::Contains && func == pg_sys::F_RANGE_CONTAINS_ELEM) {
                    return self.residual(n, Rule::CrossTypeOperand);
                }
                let arg = self.expr(val_side);
                return PlanPred::Filter { kind: FilterKind::Range(rop), col, arg, json_typed };
            }
            if func == pg_sys::F_TEXTLIKE {
                // a byte prefix is LIKE's answer only under a deterministic collation (PG18's LIKE
                // under a nondeterministic one compares by it), the expression's own
                let input = pg_sys::exprInputCollation(n);
                let deterministic = input == pg_sys::InvalidOid || pg_sys::get_collation_isdeterministic(input);
                if kind != ColumnKind::Keyword || !is_c_collation(collation) || !deterministic {
                    return self.residual(n, Rule::KeywordOrderNeedsCCollation);
                }
                let Some(pattern) = const_text(val_side) else { return self.residual(n, Rule::Unrecognized) };
                let Some(prefix) = pattern.strip_suffix('%').filter(|p| !p.contains(['%', '_', '\\'])) else { return self.residual(n, Rule::Unrecognized) };
                let arg = self.expr(make_text_const(prefix));
                return PlanPred::Filter { kind: FilterKind::Prefix, col, arg, json_typed };
            }
            let Some(cmp) = btree_cmp(op, ty) else { return self.residual(n, Rule::NonDefaultOperator) };
            let vt = pg_sys::exprType(strip(val_side));
            if vt != ty && !(kind == ColumnKind::Int && is_int(vt)) {
                return self.residual(n, Rule::CrossTypeOperand);
            }
            if kind == ColumnKind::Keyword {
                let c = pg_sys::exprInputCollation(n);
                if c != pg_sys::InvalidOid && !pg_sys::get_collation_isdeterministic(c) {
                    return self.residual(n, Rule::NondeterministicCollation);
                }
                if !matches!(cmp, CmpOp::Eq | CmpOp::Ne) && !is_c_collation(c) {
                    return self.residual(n, Rule::KeywordOrderNeedsCCollation);
                }
            }
            if let (ColumnKind::Numeric { scale }, Some(v)) = (&kind, const_numeric(val_side)) {
                if crate::row::rescale(&v, *scale).is_none() {
                    return self.residual(n, Rule::NumericConstantNotAtScale);
                }
            }
            let arg = self.expr(val_side);
            PlanPred::Filter { kind: FilterKind::Cmp(cmp), col, arg, json_typed }
        }
    }

    /// `col = ANY(array)`.
    unsafe fn in_filter(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let s = n.cast::<pg_sys::ScalarArrayOpExpr>();
            let l = PgList::<pg_sys::Node>::from_pg((*s).args);
            let (Some(left), Some(right)) = (l.get_ptr(0), l.get_ptr(1)) else { return self.residual(n, Rule::Unrecognized) };
            if !(*s).useOr {
                return self.residual(n, Rule::Unrecognized);
            }
            let (col, kind, json_typed, ty, _) = match self.covered(left) {
                Ok(c) => c,
                Err(rule) => return self.residual(n, rule),
            };
            if btree_cmp((*s).opno, ty) != Some(CmpOp::Eq) {
                return self.residual(n, Rule::NonDefaultOperator);
            }
            if let Err(rule) = self.is_value(right) {
                return self.residual(n, rule);
            }
            if pg_sys::get_element_type(pg_sys::exprType(right)) != ty {
                return self.residual(n, Rule::CrossTypeOperand);
            }
            if kind == ColumnKind::Keyword {
                let c = pg_sys::exprInputCollation(n);
                if c != pg_sys::InvalidOid && !pg_sys::get_collation_isdeterministic(c) {
                    return self.residual(n, Rule::NondeterministicCollation);
                }
            }
            let arg = self.expr(right);
            PlanPred::Filter { kind: FilterKind::In, col, arg, json_typed }
        }
    }

    /// `col IS [NOT] NULL`.
    unsafe fn null_test(&mut self, n: *mut pg_sys::Node) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            let t = n.cast::<pg_sys::NullTest>();
            let (col, _, json_typed, _, _) = match self.covered((*t).arg.cast()) {
                Ok(c) => c,
                Err(rule) => return self.residual(n, rule),
            };
            let not_null = (*t).nulltesttype == pg_sys::NullTestType::IS_NOT_NULL;
            if self.is_json_column(col) && !not_null {
                return self.residual(n, Rule::JsonIsNull);
            }
            let f = PlanPred::Filter { kind: FilterKind::IsNull, col, arg: u16::MAX, json_typed };
            if not_null { PlanPred::Not(Box::new(f)) } else { f }
        }
    }

    fn is_json_column(&self, col: u16) -> bool {
        col as usize >= self.desc.base.columns.len()
    }

    /// A bare bool column (`WHERE flag`), as `flag = true`.
    unsafe fn column_filter(&mut self, n: *mut pg_sys::Node, kind: FilterKind, _: Option<()>, value: Option<bool>) -> PlanPred {
        // SAFETY: as above.
        unsafe {
            match self.covered(n) {
                Ok((col, ColumnKind::Bool, json_typed, _, _)) => {
                    let arg = self.expr(make_bool_const(value.unwrap_or(true)));
                    PlanPred::Filter { kind, col, arg, json_typed }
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
            if tag(n) == pg_sys::NodeTag::T_BoolExpr {
                let b = n.cast::<pg_sys::BoolExpr>();
                let args = PgList::<pg_sys::Node>::from_pg((*b).args);
                match (*b).boolop {
                    pg_sys::BoolExprType::AND_EXPR => return PlanPred::And(args.iter_ptr().map(|a| self.walk(a)).collect()),
                    pg_sys::BoolExprType::OR_EXPR => return PlanPred::Or(args.iter_ptr().map(|a| self.walk(a)).collect()),
                    _ => {
                        let inner = args.get_ptr(0).unwrap();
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

fn is_c_collation(c: pg_sys::Oid) -> bool {
    c == pg_sys::C_COLLATION_OID || c == pg_sys::Oid::from(951) // POSIX
}

/// The comparison `op` is, if it is a member of the default btree opfamily of type `ty` (or, for
/// integers, of `integer_ops`), or the negator of its `=`.
unsafe fn btree_cmp(op: pg_sys::Oid, ty: pg_sys::Oid) -> Option<CmpOp> {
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

unsafe fn const_numeric(n: *mut pg_sys::Node) -> Option<String> {
    // SAFETY: a Const numeric, printed by numeric_out.
    unsafe {
        let n = strip(n);
        if tag(n) != pg_sys::NodeTag::T_Const || (*n.cast::<pg_sys::Const>()).consttype != pg_sys::NUMERICOID || (*n.cast::<pg_sys::Const>()).constisnull {
            return None;
        }
        pgrx::direct_function_call::<&std::ffi::CStr>(pg_sys::numeric_out, &[Some((*n.cast::<pg_sys::Const>()).constvalue)]).map(|c| c.to_string_lossy().into_owned())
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
unsafe fn deparse(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, n: *mut pg_sys::Node) -> String {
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
    // SAFETY: deparse_expression over the query's range table, of a copy.
    unsafe {
        let n = exec_params_as_extern(n, std::ptr::null_mut());
        let rte = *(*root).simple_rte_array.add((*rel).relid as usize);
        let name = pg_sys::get_rel_name((*rte).relid);
        let cx = pg_sys::deparse_context_for(name, (*rte).relid);
        let s = pg_sys::deparse_expression(n, cx, false, false);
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

/// Whether `left` (a `==>`'s left side) is a text field of `index`: any key column, or a jsonb
/// path on one of its jsonb columns.
pub(crate) unsafe fn leaf_matches(index: *mut pg_sys::IndexOptInfo, left: *mut pg_sys::Node) -> bool {
    // SAFETY: the planner's index info and nodes read by their tags.
    unsafe {
        let n = strip(left);
        if (0..(*index).nkeycolumns).any(|c| pg_sys::match_index_to_operand(n, c, index)) {
            return true;
        }
        // a jsonb path: `->>`/`#>>` with constant keys over `->` with constant keys over a jsonb
        // key column, nothing else (an expression over a column is not that column)
        if tag(n) != pg_sys::NodeTag::T_OpExpr {
            return false;
        }
        let Some((mut cur, key)) = args2(n) else { return false };
        let ok = match pg_sys::get_opcode((*n.cast::<pg_sys::OpExpr>()).opno).to_u32() {
            pg_sys::F_JSONB_OBJECT_FIELD_TEXT => const_text(key).is_some(),
            pg_sys::F_JSONB_EXTRACT_PATH_TEXT => const_text_array(key).is_some_and(|k| object_keys_only(&k)),
            _ => false,
        };
        if !ok {
            return false;
        }
        loop {
            cur = strip(cur);
            if (0..(*index).nkeycolumns).any(|c| pg_sys::match_index_to_operand(cur, c, index)) {
                return pg_sys::exprType(cur) == pg_sys::JSONBOID;
            }
            if tag(cur) != pg_sys::NodeTag::T_OpExpr || pg_sys::get_opcode((*cur.cast::<pg_sys::OpExpr>()).opno).to_u32() != pg_sys::F_JSONB_OBJECT_FIELD {
                return false;
            }
            let Some((l, k)) = args2(cur) else { return false };
            if const_text(k).is_none() {
                return false;
            }
            cur = l;
        }
    }
}

/// Builds `rel`'s tree from its restrictions, for `index` whose descriptor is `desc`.
pub(crate) unsafe fn build(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &Descriptor, ops: MatchOps) -> Built {
    let mut cx = Ctx { root, rel, index, desc, ops, out: Built { tree: Tree { pred: PlanPred::True, leaves: Vec::new(), residuals: Vec::new(), implied: Vec::new() }, exprs: Vec::new(), leaf_exprs: Vec::new() } };
    // SAFETY: the planner's restrictions for this relation.
    unsafe {
        let security = (*root).qual_security_level;
        let mut top = Vec::new();
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).iter_ptr() {
            let clause = (*r).clause.cast::<pg_sys::Node>();
            if security > 0 && (*r).security_level < security {
                cx.register_nested_leaves(clause);
                top.push(cx.residual(clause, Rule::SecurityQual));
                continue;
            }
            let p = cx.walk(clause);
            if let PlanPred::Leaf(i) = p {
                cx.out.tree.implied.push(i);
            }
            top.push(p);
        }
        cx.out.tree.pred = PlanPred::And(top);
    }
    cx.out
}

impl PlanPred {
    pub(crate) fn has_residual(&self) -> bool {
        match self {
            PlanPred::Residual { .. } => true,
            PlanPred::And(v) | PlanPred::Or(v) => v.iter().any(PlanPred::has_residual),
            PlanPred::Not(p) => p.has_residual(),
            _ => false,
        }
    }

    pub(crate) fn has_json_typed_filter(&self) -> bool {
        match self {
            PlanPred::Filter { json_typed, .. } => *json_typed,
            PlanPred::And(v) | PlanPred::Or(v) => v.iter().any(PlanPred::has_json_typed_filter),
            PlanPred::Not(p) => p.has_json_typed_filter(),
            _ => false,
        }
    }

    /// The tree the engine evaluates (spec: "each residual subtree replaced by True"), with
    /// impure typed jsonb filters True and unknown leaves (NULL query text, path still absent)
    /// False, together with a NOT directly above them; AND drops True and OR drops False, nothing
    /// else simplified.
    pub(crate) fn candidate(&self, impure: &BTreeSet<u16>, unknown: &BTreeSet<u16>) -> PlanPred {
        let atom_true = |p: &PlanPred| match p {
            PlanPred::Residual { .. } => true,
            PlanPred::Filter { col, json_typed: true, .. } => impure.contains(col),
            _ => false,
        };
        let atom_false = |p: &PlanPred| matches!(p, PlanPred::Leaf(i) | PlanPred::Absent(i) if unknown.contains(i));
        match self {
            p if atom_true(p) => PlanPred::True,
            p if atom_false(p) => PlanPred::False,
            PlanPred::Not(p) if atom_true(p) => PlanPred::True,
            PlanPred::Not(p) if atom_false(p) => PlanPred::False,
            PlanPred::And(v) => {
                let kids: Vec<PlanPred> = v.iter().map(|c| c.candidate(impure, unknown)).filter(|c| *c != PlanPred::True).collect();
                if kids.iter().any(|c| *c == PlanPred::False) {
                    // still keep every leaf in the engine's tree, so each reports its value
                    PlanPred::And(kids)
                } else if kids.is_empty() {
                    PlanPred::True
                } else {
                    PlanPred::And(kids)
                }
            }
            PlanPred::Or(v) => {
                let kids: Vec<PlanPred> = v.iter().map(|c| c.candidate(impure, unknown)).filter(|c| *c != PlanPred::False).collect();
                if kids.is_empty() { PlanPred::False } else { PlanPred::Or(kids) }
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
            PlanPred::Or(v) => !v.is_empty() && v.iter().all(PlanPred::narrows),
            _ => true,
        }
    }
}

impl Tree {
    /// Whether the index part admits every row (then only the matcher scan answers).
    pub(crate) fn admits_every_row(&self) -> bool {
        let absent: BTreeSet<u16> = BTreeSet::new();
        !self.pred.candidate(&BTreeSet::new(), &absent).narrows()
    }

    pub(crate) fn has_leaf(&self) -> bool {
        !self.leaves.is_empty()
    }

    /// Each leaf's index among the engine Pred's leaves in depth-first order (the order of
    /// `Cursor::leaves()`), for the candidate `cand`; None for leaves not in it.
    pub(crate) fn engine_leaf_indexes(&self, cand: &PlanPred) -> Vec<Option<usize>> {
        let mut order = Vec::new();
        fn visit(p: &PlanPred, order: &mut Vec<u16>) {
            match p {
                PlanPred::Leaf(i) | PlanPred::Absent(i) => order.push(*i),
                PlanPred::And(v) | PlanPred::Or(v) => v.iter().for_each(|c| visit(c, order)),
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
                    o.extend_from_slice(&(v.len() as u16).to_le_bytes());
                    v.iter().for_each(|c| pred(o, c));
                }
                PlanPred::Not(c) => {
                    o.push(3);
                    pred(o, c)
                }
                PlanPred::Leaf(i) | PlanPred::Absent(i) => {
                    o.push(if matches!(p, PlanPred::Leaf(_)) { 4 } else { 5 });
                    o.extend_from_slice(&i.to_le_bytes())
                }
                PlanPred::Filter { kind, col, arg, json_typed } => {
                    o.push(6);
                    let (k, sub) = match kind {
                        FilterKind::Cmp(c) => (0, *c as u8),
                        FilterKind::In => (1, 0),
                        FilterKind::Prefix => (2, 0),
                        FilterKind::IsNull => (3, 0),
                        FilterKind::Range(r) => (4, *r as u8),
                    };
                    o.extend_from_slice(&[k, sub, *json_typed as u8]);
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
        o.extend_from_slice(&(self.leaves.len() as u16).to_le_bytes());
        for l in &self.leaves {
            match &l.target {
                LeafTarget::Field(f) => {
                    o.push(0);
                    o.extend_from_slice(&f.to_le_bytes())
                }
                LeafTarget::Path(c, p) => {
                    o.push(1);
                    o.extend_from_slice(&c.to_le_bytes());
                    o.extend_from_slice(&(p.len() as u16).to_le_bytes());
                    for k in p {
                        o.extend_from_slice(&(k.len() as u32).to_le_bytes());
                        o.extend_from_slice(k.as_bytes());
                    }
                }
            }
            o.extend_from_slice(&l.query.to_le_bytes());
            o.extend_from_slice(&l.key.to_le_bytes());
            o.push(l.in_tree as u8);
        }
        o.extend_from_slice(&(self.residuals.len() as u16).to_le_bytes());
        for r in &self.residuals {
            o.extend_from_slice(&(r.len() as u32).to_le_bytes());
            o.extend_from_slice(r.as_bytes());
        }
        o.extend_from_slice(&(self.implied.len() as u16).to_le_bytes());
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
                4 => PlanPred::Leaf(r.u16()),
                5 => PlanPred::Absent(r.u16()),
                6 => {
                    let (k, sub, json_typed) = (r.u8(), r.u8(), r.u8() != 0);
                    let cmp = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
                    let rng = [RangeOp::Overlaps, RangeOp::Contains, RangeOp::ContainedBy];
                    let kind = match k {
                        0 => FilterKind::Cmp(cmp[sub as usize]),
                        1 => FilterKind::In,
                        2 => FilterKind::Prefix,
                        3 => FilterKind::IsNull,
                        _ => FilterKind::Range(rng[sub as usize]),
                    };
                    let (col, arg) = (r.u16(), r.u16());
                    PlanPred::Filter { kind, col, arg, json_typed }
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
                LeafEntry { target, query: r.u16(), key: r.u16(), in_tree: r.u8() != 0 }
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
                PlanPred::Not(c) => format!("Not({})", d(t, c)),
                PlanPred::Leaf(i) => format!("Leaf {i}"),
                PlanPred::Absent(i) => format!("Absent {i}"),
                PlanPred::Filter { kind, col, json_typed, .. } => format!("Filter {kind:?} col {col}{}", if *json_typed { " json" } else { "" }),
                PlanPred::Residual { rule, .. } => format!("Residual({rule:?})"),
                PlanPred::True => "True".into(),
                PlanPred::False => "False".into(),
            }
        }
        d(self, &self.pred)
    }
}

/// What `to_engine` needs from the scan: each custom_exprs value evaluated at scan start (None
/// for NULL), with its type, and how to resolve a leaf's field and analyzer.
pub(crate) struct Inputs<'a> {
    pub(crate) values: &'a [Option<(pg_sys::Datum, pg_sys::Oid)>],
    pub(crate) desc: &'a Descriptor,
    pub(crate) field_of: &'a dyn Fn(&LeafTarget) -> Option<u16>,
    pub(crate) analyzer_of: &'a dyn Fn(u16) -> bitbm25::Analyzer,
}

/// The engine's `Pred` for candidate `cand`: leaves parsed with their field's search analyzer
/// from evaluated query texts, filters with their evaluated values converted to the column's
/// kind. A filter whose value can't be represented exactly (a numeric not exact at the column's
/// scale) becomes True, with a NOT directly above it: Postgres decides it from the heap.
pub(crate) fn to_engine(cand: &PlanPred, tree: &Tree, inp: &Inputs) -> std::io::Result<Pred> {
    Ok(match cand {
        PlanPred::And(v) => Pred::And(v.iter().map(|c| to_engine(c, tree, inp)).collect::<Result<_, _>>()?),
        PlanPred::Or(v) => Pred::Or(v.iter().map(|c| to_engine(c, tree, inp)).collect::<Result<_, _>>()?),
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
            let text = match inp.values[l.query as usize] {
                // SAFETY: an evaluated text datum.
                Some((d, _)) => unsafe { <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID) }.unwrap_or(""),
                None => "",
            };
            Pred::Leaf { field, query: bitbm25::Query::parse_tin(&(inp.analyzer_of)(field), text)?, weight: Weighting::Bm25 }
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
    let input = |arg: u16| inp.values.get(arg as usize).copied().flatten();
    // SAFETY: evaluated datums of the types recorded with them.
    let f = unsafe {
        match kind {
            FilterKind::IsNull => Filter::IsNull(*col),
            FilterKind::Cmp(op) => Filter::Cmp { col: *col, op: *op, value: match input(*arg) {
                Some((d, t)) => crate::row::value_exact(d, t, &k)?,
                None => Value::Null,
            } },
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
                Some((d, _)) => crate::row::array_exact(d, &k)?,
                None => Vec::new(),
            } },
        }
    };
    Some(Pred::Filter(f))
}
