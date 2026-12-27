//! A `==>` whose document no scan of its query level returns: a row of a query around it, which the level
//! gets as a parameter, the row that an INSERT writes, or a row of a subquery or CTE that Postgres plans
//! on its own (LIMIT, DISTINCT, GROUP BY). No table that the level scans has an index that holds it, so
//! neither a scan nor `shape::bind_outside` can answer it. While Postgres simplifies the level's
//! expressions the document still names its table, or the subquery's target list does. That is when
//! Postgres asks `bitbm25.match_support`, the planner support function of `==>`, which writes
//! `bitbm25.match_bound` on the index that reads the document.

use std::ffi::c_void;

use pgrx::prelude::*;

use crate::functions::Doc;
use crate::scan::shape::{agreed, bound_call, match_bound_oids, match_bound_part_oids, tableoid_of};
use crate::scan::MatchOps;

/// The location of the index argument in a call written here, by which `again` knows it: no parsed
/// constant has it, and Postgres copies a location with its node but neither compares nor prints it.
const WRITTEN_HERE: i32 = -2;

#[no_mangle]
#[doc(hidden)]
pub extern "C" fn pg_finfo_bitbm25_match_support() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

/// The planner support function of both `==>` operators: a `SupportRequestSimplify` whose document comes
/// from elsewhere gets the call it is bound to, every other request a NULL pointer.
///
/// Postgres asks for each `==>` of each statement, so what a scan answers is told by plain reads, which
/// can't fail, without pgrx's guard. (Asking loads the library, too: its hooks see a session's first
/// `==>` statement whole.)
#[no_mangle]
pub unsafe extern "C-unwind" fn bitbm25_match_support(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    #[pg_guard]
    unsafe extern "C-unwind" fn bind(root: *mut pg_sys::PlannerInfo, call: *mut pg_sys::FuncExpr) -> *mut pg_sys::Node {
        // SAFETY: as below.
        unsafe {
            let &[doc, query] = elements((*call).args) else { return std::ptr::null_mut() };
            if goes_inside((*root).parse, doc) {
                return std::ptr::null_mut();
            }
            bound(root, doc, query, (*call).inputcollid).map_or(std::ptr::null_mut(), |f| f.cast())
        }
    }
    // SAFETY: the planner calls a support function with one argument, its request node.
    unsafe {
        let req = (*(*fcinfo).args.as_ptr()).value.cast_mut_ptr::<pg_sys::SupportRequestSimplify>();
        if (*req).type_ != pg_sys::NodeTag::T_SupportRequestSimplify || (*req).root.is_null() || (*(*req).root).parse.is_null() {
            return pg_sys::Datum::from(0);
        }
        if !elements((*(*req).fcall).args).first().is_some_and(|&doc| from_elsewhere((*(*req).root).parse, doc)) {
            return pg_sys::Datum::from(0);
        }
        pg_sys::Datum::from(bind((*req).root, (*req).fcall))
    }
}

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

/// The nodes of `list`.
unsafe fn elements<'a>(list: *mut pg_sys::List) -> &'a [*mut pg_sys::Node] {
    // SAFETY: a List of nodes, or NIL.
    unsafe { if list.is_null() { &[] } else { std::slice::from_raw_parts((*list).elements.cast(), (*list).length as usize) } }
}

/// Whether relation `varno` of `parse` is the row that it inserts, or the one that ON CONFLICT kept it from
/// inserting (`excluded`): no FROM holds either.
unsafe fn inserted(parse: *mut pg_sys::Query, varno: i32) -> bool {
    // SAFETY: a query's own nodes.
    unsafe {
        let conflict = (*parse).onConflict;
        (*parse).commandType == pg_sys::CmdType::CMD_INSERT && (varno == (*parse).resultRelation || !conflict.is_null() && varno == (*conflict).exclRelIndex)
    }
}

/// Whether `doc`, of an expression of `parse`, may come from elsewhere: it reads a column that no scan of
/// `parse`'s own returns, or it is an expression that these plain reads don't follow. (Called without pgrx's
/// guard, so it calls nothing of Postgres; and a loop, so that no document is too deep for it.)
unsafe fn from_elsewhere(parse: *mut pg_sys::Query, doc: *mut pg_sys::Node) -> bool {
    use pg_sys::NodeTag as T;
    let (mut node, mut rest) = (doc, Vec::<*mut pg_sys::Node>::new());
    // SAFETY: a planner expression, read by its tags.
    unsafe {
        loop {
            if !node.is_null() {
                match tag(node) {
                    T::T_Var => {
                        let v = &*node.cast::<pg_sys::Var>();
                        if v.varlevelsup > 0 || inserted(parse, v.varno) {
                            return true;
                        }
                        if let Some(&r) = elements((*parse).rtable).get((v.varno as usize).wrapping_sub(1)) {
                            let r = &*r.cast::<pg_sys::RangeTblEntry>();
                            match r.rtekind {
                                pg_sys::RTEKind::RTE_SUBQUERY | pg_sys::RTEKind::RTE_CTE => return true,
                                // (a column that the query groups by, until Postgres puts its expression in)
                                #[cfg(feature = "pg18")]
                                pg_sys::RTEKind::RTE_GROUP => rest.extend(elements(r.groupexprs).get((v.varattno as usize).wrapping_sub(1))),
                                _ => {}
                            }
                        }
                    }
                    T::T_Const | T::T_Param | T::T_CaseTestExpr => {}
                    T::T_RelabelType => rest.push((*node.cast::<pg_sys::RelabelType>()).arg.cast()),
                    T::T_CoerceViaIO => rest.push((*node.cast::<pg_sys::CoerceViaIO>()).arg.cast()),
                    T::T_CollateExpr => rest.push((*node.cast::<pg_sys::CollateExpr>()).arg.cast()),
                    T::T_OpExpr | T::T_DistinctExpr | T::T_NullIfExpr => rest.extend(elements((*node.cast::<pg_sys::OpExpr>()).args)),
                    T::T_FuncExpr => rest.extend(elements((*node.cast::<pg_sys::FuncExpr>()).args)),
                    T::T_BoolExpr => rest.extend(elements((*node.cast::<pg_sys::BoolExpr>()).args)),
                    T::T_CoalesceExpr => rest.extend(elements((*node.cast::<pg_sys::CoalesceExpr>()).args)),
                    T::T_MinMaxExpr => rest.extend(elements((*node.cast::<pg_sys::MinMaxExpr>()).args)),
                    T::T_ArrayExpr => rest.extend(elements((*node.cast::<pg_sys::ArrayExpr>()).elements)),
                    T::T_NullTest => rest.push((*node.cast::<pg_sys::NullTest>()).arg.cast()),
                    T::T_CaseExpr => {
                        let c = &*node.cast::<pg_sys::CaseExpr>();
                        rest.push(c.arg.cast());
                        rest.push(c.defresult.cast());
                        rest.extend(elements(c.args));
                    }
                    T::T_CaseWhen => {
                        let w = &*node.cast::<pg_sys::CaseWhen>();
                        rest.push(w.expr.cast());
                        rest.push(w.result.cast());
                    }
                    _ => return true,
                }
            }
            match rest.pop() {
                Some(next) => node = next,
                None => return false,
            }
        }
    }
}

/// Whether Postgres surely pushes the `==>` on `doc` down into the subquery that `doc` is an output of, whose
/// scan answers it: to bind it here would look the indexes up only for `again` to take it back. It is so of
/// a condition of WHERE itself, on a column of the only relation in FROM, a subquery that has none of what
/// `subquery_is_pushdown_safe` and `qual_is_pushdown_safe` refuse. The place of the column in the statement's
/// text says that this is that condition, and not one elsewhere in the query, or in an EXISTS of it, if the
/// query names it there only once: a subquery that was pulled up leaves copies of one place.
unsafe fn goes_inside(parse: *mut pg_sys::Query, doc: *mut pg_sys::Node) -> bool {
    /// Counts the columns of a query's own level that are the one sought, place included. (Unguarded, inside
    /// the guard of the call that starts the walk, as `plan::ctid_calls_in`'s: guards at each node would run
    /// out of stack on an expression that Postgres's own walks get through.)
    unsafe extern "C-unwind" fn count(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is the column sought and the count.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_Var {
                let (sought, n) = &mut *cx.cast::<(&pg_sys::Var, usize)>();
                *n += same(sought, &*node.cast::<pg_sys::Var>()) as usize;
                return false;
            }
            crate::scan::plan::unguarded_walker(node, Some(count), cx)
        }
    }
    fn same(a: &pg_sys::Var, b: &pg_sys::Var) -> bool {
        (a.varno, a.varattno, a.varlevelsup, a.location) == (b.varno, b.varattno, b.varlevelsup, b.location)
    }
    /// The column that `doc` is, with the relabeling of a varchar taken off.
    unsafe fn column<'a>(doc: *mut pg_sys::Node) -> Option<&'a pg_sys::Var> {
        // SAFETY: a planner expression.
        unsafe {
            match tag(doc) {
                pg_sys::NodeTag::T_RelabelType => column((*doc.cast::<pg_sys::RelabelType>()).arg.cast()),
                pg_sys::NodeTag::T_Var => Some(&*doc.cast::<pg_sys::Var>()),
                _ => None,
            }
        }
    }
    // SAFETY: the statement's parse tree, read only.
    unsafe {
        let Some(v) = column(doc).filter(|v| v.varlevelsup == 0 && v.varattno > 0 && v.location >= 0) else { return false };
        let from = (*parse).jointree;
        let &[only] = elements(if from.is_null() { return false } else { (*from).fromlist }) else { return false };
        if tag(only) != pg_sys::NodeTag::T_RangeTblRef || (*only.cast::<pg_sys::RangeTblRef>()).rtindex != v.varno {
            return false;
        }
        let Some(&rte) = elements((*parse).rtable).get((v.varno as usize).wrapping_sub(1)) else { return false };
        let rte = &*rte.cast::<pg_sys::RangeTblEntry>();
        if rte.rtekind != pg_sys::RTEKind::RTE_SUBQUERY || rte.security_barrier || rte.subquery.is_null() {
            return false;
        }
        let sub = &*rte.subquery;
        if sub.commandType != pg_sys::CmdType::CMD_SELECT
            || !sub.limitCount.is_null()
            || !sub.limitOffset.is_null()
            || !sub.setOperations.is_null()
            || !sub.groupingSets.is_null()
            || sub.hasDistinctOn
            || sub.hasWindowFuncs
            || sub.hasTargetSRFs
        {
            return false;
        }
        let output = elements(sub.targetList).iter().map(|&t| &*t.cast::<pg_sys::TargetEntry>()).find(|t| t.resno == v.varattno);
        if !output.is_some_and(|t| tag(t.expr.cast()) == pg_sys::NodeTag::T_Var) || v.varcollid != pg_sys::InvalidOid && !pg_sys::get_collation_isdeterministic(v.varcollid) {
            return false;
        }
        let quals = (*from).quals;
        if quals.is_null() {
            return false;
        }
        let one = [quals];
        let conditions = if tag(quals) == pg_sys::NodeTag::T_BoolExpr && (*quals.cast::<pg_sys::BoolExpr>()).boolop == pg_sys::BoolExprType::AND_EXPR { elements((*quals.cast::<pg_sys::BoolExpr>()).args) } else { &one };
        let Some(operators) = crate::scan::match_operators() else { return false };
        let condition = conditions.iter().any(|&c| {
            tag(c) == pg_sys::NodeTag::T_OpExpr
                && operators.has((*c.cast::<pg_sys::OpExpr>()).opno)
                && matches!(elements((*c.cast::<pg_sys::OpExpr>()).args), &[d, q] if column(d).is_some_and(|d| same(d, v))
                    && !pg_sys::contain_var_clause(q) && !pg_sys::contain_subplans(q) && !pg_sys::contain_volatile_functions(q))
        });
        if !condition {
            return false;
        }
        let mut found = (v, 0usize);
        pg_sys::query_tree_walker_impl(parse, Some(count), (&raw mut found).cast(), pg_sys::QTW_IGNORE_RC_SUBQUERIES as i32);
        found.1 == 1
    }
}

/// `doc ==> query` in an expression of `root`'s level as a call on the index that reads `doc`, a
/// document from elsewhere; None if the range tables don't say surely which index does. Every
/// bitbm25 index of its table joins the plan's dependencies.
unsafe fn bound(root: *mut pg_sys::PlannerInfo, doc: *mut pg_sys::Node, query: *mut pg_sys::Node, collation: pg_sys::Oid) -> Option<*mut pg_sys::FuncExpr> {
    // SAFETY: the planner's roots, their parse trees and an expression of this level.
    unsafe {
        let d = Doc::of(root, doc)?;
        let (q, varno, table, column) = d.base?;
        let partitioned = pg_sys::get_rel_relkind(table) == pg_sys::RELKIND_PARTITIONED_TABLE as std::ffi::c_char;
        let ours = if d.through_queries() {
            // plainly a table's column (its partition isn't in the output), and not of one arm of a UNION ALL
            tag(column) == pg_sys::NodeTag::T_Var && !partitioned && !of_an_arm(root, doc)
        } else {
            d.up > 0 || inserted(q, varno)
        };
        // (a stand-in root, for a function in FROM of a subquery that is pulled up, is a level off and has no
        // join domains: a column from further out would be read as another query's)
        if !ours || d.up > 0 && ((*root).join_domains.is_null() || exists_compares(root)) {
            return None;
        }
        let rte = pg_sys::list_nth((*q).rtable, varno - 1).cast::<pg_sys::RangeTblEntry>();
        // no index of an inheritance parent ties its children's together
        if (*rte).inh && !partitioned && pg_sys::has_subclass(table) {
            return None;
        }
        // a group of a partitioned table's rows is of no one partition
        if partitioned && reads_groups(q) {
            return None;
        }
        let (functions, kind) = if partitioned { (match_bound_part_oids()?, pg_sys::RELKIND_PARTITIONED_INDEX) } else { (match_bound_oids()?, pg_sys::RELKIND_INDEX) };
        let held = d.held(kind, |index| (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, index));
        for h in &held {
            // (for the plan and its execution, as the planner locks a scanned table's)
            pg_sys::LockRelationOid(h.index, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        }
        let target = agreed(&held.iter().map(|h| (h.index, h.column, h.attribute())).collect::<Vec<_>>())?;
        let tableoid = partitioned.then(|| {
            let own: *mut pg_sys::Node = pg_sys::copyObjectImpl(doc.cast()).cast();
            pg_sys::IncrementVarSublevelsUp(own, -(d.up as i32), 0);
            // (`excluded` has none; its partition is that of the row it met)
            let row = if inserted(q, varno) { (*q).resultRelation } else { varno };
            let t = tableoid_of(own, row as pg_sys::Index);
            (*t).varlevelsup = d.up as pg_sys::Index;
            // (a subquery in FROM is planned once the relations beside it have their targets, made from the
            // columns that it read as it was written)
            let home = d.home_root();
            if d.up > 0 && !(*home).simple_rel_array.is_null() {
                crate::scan::plan::carry_partitions_tableoid(home, varno as pg_sys::Index);
            }
            t
        });
        let call = bound_call((doc, query), functions, target, tableoid, collation, -1);
        let index = index_argument(call).expect("a call's index");
        (*index).location = WRITTEN_HERE;
        Some(call)
    }
}

/// Whether `doc` is of a relation of `root` that is an arm of a flattened UNION ALL: Postgres gives each arm
/// the clauses over the whole, and the other arms' tables have no index that answers theirs.
unsafe fn of_an_arm(root: *mut pg_sys::PlannerInfo, doc: *mut pg_sys::Node) -> bool {
    // SAFETY: the planner's list of parents and children, and an expression of `root`'s level.
    unsafe {
        let arms = elements((*root).append_rel_list);
        !arms.is_empty() && {
            let relations = pg_sys::pull_varnos(root, doc);
            arms.iter().any(|&a| pg_sys::bms_is_member((*a.cast::<pg_sys::AppendRelInfo>()).child_relid as i32, relations))
        }
    }
}

/// The document and query of a call that was written here: what a `==>` of the statement became.
pub(crate) unsafe fn written(call: *mut pg_sys::FuncExpr) -> Option<(*mut pg_sys::Node, *mut pg_sys::Node)> {
    // SAFETY: a call's arguments.
    unsafe {
        let args = elements((*call).args);
        index_argument(call).filter(|&i| (*i).location == WRITTEN_HERE).map(|_| (args[0], args[1]))
    }
}

/// Whether `q` groups its rows and has a correlated subquery that may be of a group: in the select list or
/// HAVING, and in no aggregate, whose arguments are of the rows. (One that is planned already is no
/// SubLink any more.)
unsafe fn reads_groups(q: *mut pg_sys::Query) -> bool {
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Aggref || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_SubLink && pg_sys::contain_vars_of_level((*node.cast::<pg_sys::SubLink>()).subselect, 1) {
                return true;
            }
            pg_sys::expression_tree_walker_impl(node, Some(walk), cx)
        }
    }
    // SAFETY: the query's own nodes, read only.
    unsafe {
        let groups = !(*q).groupClause.is_null() || !(*q).groupingSets.is_null() || (*q).hasAggs || !(*q).havingQual.is_null();
        groups && (walk((*q).targetList.cast(), std::ptr::null_mut()) || walk((*q).havingQual, std::ptr::null_mut()))
    }
}

/// The constant that names the index of a `bitbm25.match_bound` or `match_bound_part` call.
unsafe fn index_argument(call: *mut pg_sys::FuncExpr) -> Option<*mut pg_sys::Const> {
    // SAFETY: a call's arguments.
    unsafe {
        let args = elements((*call).args);
        let index = *args.get(args.len().checked_sub(2)?)?;
        (tag(index) == pg_sys::NodeTag::T_Const).then_some(index.cast())
    }
}

/// `match_bound`'s own `SupportRequestSimplify`: a call that `bitbm25.match_support` wrote is bound again
/// by the query that it is planned in, or is a `==>` again where that query's scan returns the document.
/// Postgres pushes a clause on a subquery's output down into it where that is safe, so its index finds
/// the rows; and it simplifies a clause under another query than its own (an EXISTS's WHERE, by
/// `convert_EXISTS_to_ANY`) before it plans it. A call whose document is a parameter by now stays, and
/// one that someone wrote names the index it wants.
pub(crate) unsafe fn again(root: *mut pg_sys::PlannerInfo, call: *mut pg_sys::FuncExpr) -> *mut pg_sys::Node {
    // SAFETY: the planner's request: its root (none outside a query) and the call.
    unsafe {
        if root.is_null() || (*root).parse.is_null() {
            return std::ptr::null_mut();
        }
        let Some((doc, query)) = written(call) else { return std::ptr::null_mut() };
        let (mut level, mut at, mut column) = (0, root, false);
        while !at.is_null() && !column {
            column = pg_sys::contain_vars_of_level(doc, level);
            (level, at) = (level + 1, (*at).parent_root);
        }
        if !column {
            return std::ptr::null_mut();
        }
        match bound(root, doc, query, (*call).inputcollid) {
            Some(new) if pg_sys::equal((*new).args.cast(), (*call).args.cast()) => std::ptr::null_mut(),
            Some(new) => new.cast(),
            None => {
                let Some(MatchOps([text, array])) = crate::scan::match_operators() else { return std::ptr::null_mut() };
                let op = if pg_sys::exprType(doc) == pg_sys::TEXTARRAYOID { array } else { text };
                let o = pg_sys::make_opclause(op, pg_sys::BOOLOID, false, doc.cast(), query.cast(), pg_sys::InvalidOid, (*call).inputcollid);
                pg_sys::set_opfuncid(o.cast());
                o.cast()
            }
        }
    }
}

/// Whether an EXISTS of `root`'s statement compares something that holds a `==>`, or calls an SQL function
/// or operator, which may be inlined to one or to such a comparison:
/// `EXISTS (SELECT 1 FROM f WHERE f.flag = (d.body ==> 'x'))`.
/// `convert_EXISTS_to_ANY` moves such an operand into `root`'s own expressions after it simplified it
/// under `root`, one level too high for its Vars, and nothing simplifies it again: what its document
/// names then can't be told from here. (Its other clauses `again` puts right. And Postgres plans the EXISTS
/// first, so what `root` simplifies before it has planned any subquery is its own.)
unsafe fn exists_compares(root: *mut pg_sys::PlannerInfo) -> bool {
    /// A `==>` or a call of an SQL function.
    #[pg_guard]
    unsafe extern "C-unwind" fn holds_match(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is the MatchOps.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            match tag(node) {
                pg_sys::NodeTag::T_OpExpr if (*cx.cast::<MatchOps>()).has((*node.cast::<pg_sys::OpExpr>()).opno) => return true,
                pg_sys::NodeTag::T_FuncExpr if language((*node.cast::<pg_sys::FuncExpr>()).funcid) == pg_sys::Oid::from(pg_sys::SQLlanguageId) => return true,
                _ => {}
            }
            pg_sys::expression_tree_walker_impl(node, Some(holds_match), cx)
        }
    }
    /// A call of an SQL function or operator.
    #[pg_guard]
    unsafe extern "C-unwind" fn holds_sql(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            let function = match tag(node) {
                pg_sys::NodeTag::T_OpExpr => pg_sys::get_opcode((*node.cast::<pg_sys::OpExpr>()).opno),
                pg_sys::NodeTag::T_FuncExpr => (*node.cast::<pg_sys::FuncExpr>()).funcid,
                _ => pg_sys::InvalidOid,
            };
            function != pg_sys::InvalidOid && language(function) == pg_sys::Oid::from(pg_sys::SQLlanguageId) || pg_sys::expression_tree_walker_impl(node, Some(holds_sql), cx)
        }
    }
    /// A comparison of such.
    #[pg_guard]
    unsafe extern "C-unwind" fn compares(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: as above.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_OpExpr && elements((*node.cast::<pg_sys::OpExpr>()).args).iter().any(|&a| holds_match(a, cx)) {
                return true;
            }
            pg_sys::expression_tree_walker_impl(node, Some(compares), cx)
        }
    }
    /// An EXISTS of this level with one in its WHERE.
    #[pg_guard]
    unsafe extern "C-unwind" fn exists(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: as above; a SubLink's query is as the parser left it.
        unsafe {
            if node.is_null() || tag(node) == pg_sys::NodeTag::T_Query {
                return false;
            }
            if tag(node) == pg_sys::NodeTag::T_SubLink && (*node.cast::<pg_sys::SubLink>()).subLinkType == pg_sys::SubLinkType::EXISTS_SUBLINK {
                let sub = (*node.cast::<pg_sys::SubLink>()).subselect.cast::<pg_sys::Query>();
                if !(*sub).jointree.is_null() && (compares((*(*sub).jointree).quals, cx) || holds_sql((*(*sub).jointree).quals, cx)) {
                    return true;
                }
            }
            pg_sys::expression_tree_walker_impl(node, Some(exists), cx)
        }
    }
    // SAFETY: the statement's expressions, read only.
    unsafe {
        let parse = (*root).parse;
        if !(*parse).hasSubLinks || !crate::functions::planned_a_subquery(root) {
            return false;
        }
        let Some(mut op) = crate::scan::match_operators() else { return true };
        let cx = (&raw mut op).cast::<c_void>();
        pg_sys::query_tree_walker_impl(parse, Some(exists), cx, pg_sys::QTW_IGNORE_RC_SUBQUERIES as i32) || exists((*root).append_rel_list.cast(), cx)
    }
}

/// The language of the function `f`.
pub(crate) unsafe fn language(f: pg_sys::Oid) -> pg_sys::Oid {
    // SAFETY: a syscache read, released.
    unsafe {
        let t = pg_sys::SearchSysCache1(pg_sys::SysCacheIdentifier::PROCOID as i32, pg_sys::Datum::from(f));
        if t.is_null() {
            return pg_sys::InvalidOid;
        }
        let h = (*t).t_data;
        let language = (*h.cast::<u8>().add((*h).t_hoff as usize).cast::<pg_sys::FormData_pg_proc>()).prolang;
        pg_sys::ReleaseSysCache(t);
        language
    }
}
