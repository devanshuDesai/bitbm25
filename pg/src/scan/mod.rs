//! The custom scan: planning (`plan`) and execution (`exec`, from Task 18).

pub(crate) mod agg;
pub(crate) mod cost;
pub(crate) mod count;
pub(crate) mod elsewhere;
pub(crate) mod exec;
pub(crate) mod matcher;
pub(crate) mod multi;
pub(crate) mod multi_exec;
pub(crate) mod plan;
pub(crate) mod pred;
pub(crate) mod shape;
pub(crate) mod spill;
pub(crate) mod variants;

use std::ffi::CStr;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use pgrx::prelude::*;

/// Plain reads of a list of pointers. pgrx's own (`get_ptr`, `iter_ptr`) ask Postgres's `list_nth` for
/// each element, inside a guard (a sigsetjmp): a fifth of the guards in the planning of a `==>`.
pub(crate) trait Elements<T> {
    /// Element `i`, if there are that many.
    fn at(&self, i: usize) -> Option<*mut T>;
    /// The elements in order, those appended meanwhile among them.
    fn ptrs(&self) -> impl Iterator<Item = *mut T> + '_;
}

impl<T> Elements<T> for pgrx::PgList<T> {
    #[inline]
    fn at(&self, i: usize) -> Option<*mut T> {
        let list = self.as_ptr();
        // SAFETY: the list that a PgList was made for (or none), whose cells are read up to its length.
        unsafe {
            if list.is_null() || i >= (*list).length as usize {
                return None;
            }
            assert!((*list).type_ == pg_sys::NodeTag::T_List, "a list of pointers");
            Some((*(*list).elements.add(i)).ptr_value.cast())
        }
    }

    #[inline]
    fn ptrs(&self) -> impl Iterator<Item = *mut T> + '_ {
        (0..).map_while(|i| self.at(i))
    }
}

/// The two `==>` operators (`text ==> text`, `text[] ==> text`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MatchOps(pub(crate) [pg_sys::Oid; 2]);

impl MatchOps {
    pub(crate) fn has(&self, op: pg_sys::Oid) -> bool {
        op != pg_sys::InvalidOid && self.0.contains(&op)
    }
}

/// The `==>` operators' oids, if the extension is installed in this database: strategy 1 of the
/// access method's default operator classes for `text` and `text[]`. Not looked up by name: the
/// search path need not hold the extension's schema (a schema-qualified `OPERATOR(...)`, a
/// function with its own search_path, a materialized view's refresh).
/// A function oid looked up once per backend for each (access method oid, user): the extension
/// made again gets a new access method oid, and `score`'s lookup depends on the user's USAGE.
fn cached(name: &'static std::ffi::CStr, lookup: fn() -> Option<pg_sys::Oid>) -> Option<pg_sys::Oid> {
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<(&'static std::ffi::CStr, pg_sys::Oid, pg_sys::Oid, Option<pg_sys::Oid>)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    // SAFETY: a syscache lookup and the current user.
    let (am, user) = unsafe { (crate::am::bitbm25_am(), pg_sys::GetUserId()) };
    if let Some(hit) = CACHE.with(|c| c.borrow().iter().find(|e| e.0 == name && e.1 == am && e.2 == user).map(|e| e.3)) {
        return hit;
    }
    let oid = lookup();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.retain(|e| e.1 == am);
        c.push((name, am, user, oid));
    });
    oid
}

/// `match_operators`' answer, and the access method's oid it is for (0: none yet).
static OPERATORS: (AtomicU32, AtomicU32, AtomicU32) = (AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0));

/// `match_operators`, if they were looked up for the access method `am`.
#[inline]
pub(crate) fn known_operators(am: pg_sys::Oid) -> Option<MatchOps> {
    let of = |o: &AtomicU32| pg_sys::Oid::from(o.load(Relaxed));
    (am != pg_sys::InvalidOid && of(&OPERATORS.0) == am && of(&OPERATORS.1) != pg_sys::InvalidOid).then(|| MatchOps([of(&OPERATORS.1), of(&OPERATORS.2)]))
}

pub(crate) fn match_operators() -> Option<MatchOps> {
    // (per backend, by the access method's oid: GetDefaultOpClass scans pg_opclass, and the
    // extension made again gets a new oid)
    // SAFETY: catalog lookups that return InvalidOid for what isn't there.
    unsafe {
        let am = crate::am::bitbm25_am();
        if am == pg_sys::InvalidOid {
            return None;
        }
        if let Some(ops) = known_operators(am) {
            return Some(ops);
        }
        let op = |ty: pg_sys::Oid| {
            let class = pg_sys::GetDefaultOpClass(ty, am);
            if class == pg_sys::InvalidOid {
                return pg_sys::InvalidOid;
            }
            pg_sys::get_opfamily_member(pg_sys::get_opclass_family(class), ty, pg_sys::TEXTOID, 1)
        };
        let text = op(pg_sys::TEXTOID);
        let ops = (text != pg_sys::InvalidOid).then(|| MatchOps([text, op(pg_sys::TEXTARRAYOID)]))?;
        OPERATORS.1.store(ops.0[0].to_u32(), Relaxed);
        OPERATORS.2.store(ops.0[1].to_u32(), Relaxed);
        OPERATORS.0.store(am.to_u32(), Relaxed);
        Some(ops)
    }
}

/// `bitbm25.score(tid)`'s oid; None for a role that may not use schema bitbm25 (it cannot call
/// the function, and the qualified lookup would raise "permission denied" for its every query).
pub(crate) fn score_function() -> Option<pg_sys::Oid> {
    cached(c"score_function", score_function_uncached)
}

fn score_function_uncached() -> Option<pg_sys::Oid> {
    // SAFETY: as above.
    let oid = unsafe {
        let nsp = pg_sys::get_namespace_oid(c"bitbm25".as_ptr(), true);
        if nsp == pg_sys::InvalidOid
            || pg_sys::object_aclcheck(pg_sys::NamespaceRelationId, nsp, pg_sys::GetUserId(), pg_sys::ACL_USAGE as pg_sys::AclMode) != pg_sys::AclResult::ACLCHECK_OK
        {
            return None;
        }
        let mut names = pgrx::PgList::<pg_sys::Node>::new();
        names.push(pg_sys::makeString(c"bitbm25".as_ptr() as *mut _).cast());
        names.push(pg_sys::makeString(c"score".as_ptr() as *mut _).cast());
        let mut tid = pg_sys::TIDOID;
        pg_sys::LookupFuncName(names.as_ptr(), 1, &mut tid, true)
    };
    (oid != pg_sys::InvalidOid).then_some(oid)
}

/// A function in schema bitbm25 with these argument types, if the role may use the schema.
fn bitbm25_function(name: &CStr, args: &[pg_sys::Oid], need_usage: bool) -> Option<pg_sys::Oid> {
    // SAFETY: catalog lookups that return InvalidOid for what isn't there. The function is found
    // by name and argument types in schema bitbm25 through pg_proc's syscache — never the search
    // path, and without the role's USAGE on the schema — and must belong to this extension, so a
    // function some role created elsewhere (or in the schema) is never called from our plans.
    unsafe {
        let ext = pg_sys::get_extension_oid(c"pg_bitbm25".as_ptr(), true);
        let nsp = pg_sys::get_namespace_oid(c"bitbm25".as_ptr(), true);
        if ext == pg_sys::InvalidOid
            || nsp == pg_sys::InvalidOid
            || need_usage && pg_sys::object_aclcheck(pg_sys::NamespaceRelationId, nsp, pg_sys::GetUserId(), pg_sys::ACL_USAGE as pg_sys::AclMode) != pg_sys::AclResult::ACLCHECK_OK
        {
            return None;
        }
        let types = pg_sys::buildoidvector(args.as_ptr(), args.len() as i32);
        let oid = pg_sys::GetSysCacheOid(
            pg_sys::SysCacheIdentifier::PROCNAMEARGSNSP as i32,
            pg_sys::Anum_pg_proc_oid as pg_sys::AttrNumber,
            pg_sys::Datum::from(name.as_ptr()),
            pg_sys::Datum::from(types),
            pg_sys::Datum::from(nsp),
            pg_sys::Datum::from(0),
        );
        (oid != pg_sys::InvalidOid && pg_sys::getExtensionOfObject(pg_sys::ProcedureRelationId, oid) == ext).then_some(oid)
    }
}

/// `bitbm25.score_bound(tid, bigint)`: a score call bound to one scan.
pub(crate) fn score_bound_function() -> Option<pg_sys::Oid> {
    cached(c"score_bound_function", score_bound_function_uncached)
}

fn score_bound_function_uncached() -> Option<pg_sys::Oid> {
    bitbm25_function(c"score_bound", &[pg_sys::TIDOID, pg_sys::INT8OID], true)
}

/// Part B's scoring functions and their bound forms (`score(tid, real, real, real, text[],
/// text[])`, `score_variant_bound(tid, bigint, int)`, `max_score(tid)`, `max_score_bound(tid,
/// bigint)`, `explain_score(tid)`, `explain_score_bound(tid, bigint, int)`), looked up as
/// `score_bound` is.
pub(crate) fn score_options_function() -> Option<pg_sys::Oid> {
    cached(c"score_options_function", || bitbm25_function(c"score", &[pg_sys::TIDOID, pg_sys::FLOAT4OID, pg_sys::FLOAT4OID, pg_sys::FLOAT4OID, pg_sys::TEXTARRAYOID, pg_sys::TEXTARRAYOID], true))
}

pub(crate) fn score_variant_bound_function() -> Option<pg_sys::Oid> {
    cached(c"score_variant_bound_function", || bitbm25_function(c"score_variant_bound", &[pg_sys::TIDOID, pg_sys::INT8OID, pg_sys::INT4OID], true))
}

pub(crate) fn max_score_function() -> Option<pg_sys::Oid> {
    cached(c"max_score_function", || bitbm25_function(c"max_score", &[pg_sys::TIDOID], true))
}

pub(crate) fn max_score_bound_function() -> Option<pg_sys::Oid> {
    cached(c"max_score_bound_function", || bitbm25_function(c"max_score_bound", &[pg_sys::TIDOID, pg_sys::INT8OID], true))
}

pub(crate) fn explain_score_function() -> Option<pg_sys::Oid> {
    cached(c"explain_score_function", || bitbm25_function(c"explain_score", &[pg_sys::TIDOID], true))
}

pub(crate) fn explain_score_bound_function() -> Option<pg_sys::Oid> {
    cached(c"explain_score_bound_function", || bitbm25_function(c"explain_score_bound", &[pg_sys::TIDOID, pg_sys::INT8OID, pg_sys::INT4OID], true))
}

/// The bound forms over a partitioned table or an inheritance parent (C2, spec §4 "Scores"),
/// which also take the row's `tableoid`: `score_bound_part(tid, oid, bigint)`,
/// `score_variant_bound_part(tid, oid, bigint, int)`, `explain_score_bound_part(tid, oid, bigint,
/// int)`, looked up as `score_bound` is.
pub(crate) fn score_bound_part_function() -> Option<pg_sys::Oid> {
    cached(c"score_bound_part_function", || bitbm25_function(c"score_bound_part", &[pg_sys::TIDOID, pg_sys::OIDOID, pg_sys::INT8OID], true))
}

pub(crate) fn score_variant_bound_part_function() -> Option<pg_sys::Oid> {
    cached(c"score_variant_bound_part_function", || bitbm25_function(c"score_variant_bound_part", &[pg_sys::TIDOID, pg_sys::OIDOID, pg_sys::INT8OID, pg_sys::INT4OID], true))
}

pub(crate) fn explain_score_bound_part_function() -> Option<pg_sys::Oid> {
    cached(c"explain_score_bound_part_function", || bitbm25_function(c"explain_score_bound_part", &[pg_sys::TIDOID, pg_sys::OIDOID, pg_sys::INT8OID, pg_sys::INT4OID], true))
}

/// `bitbm25.leaf(bigint, int)`: a `==>`'s per-row value from its scan. The planner writes it into
/// the scan's quals whatever the role (a plan's function calls need EXECUTE, not schema USAGE), so
/// it's looked up without a USAGE check.
pub(crate) fn leaf_function() -> Option<pg_sys::Oid> {
    cached(c"leaf_function", leaf_function_uncached)
}

fn leaf_function_uncached() -> Option<pg_sys::Oid> {
    bitbm25_function(c"leaf", &[pg_sys::INT8OID, pg_sys::INT4OID], false)
}

/// `bitbm25.facet(anyelement)` and `bitbm25.facet(anyelement, int)`, the aggregates the aggregate
/// scan computes as facets.
pub(crate) fn facet_functions() -> [Option<pg_sys::Oid>; 2] {
    [
        cached(c"facet_function", || bitbm25_function(c"facet", &[pg_sys::ANYELEMENTOID], false)),
        cached(c"facet_top_function", || bitbm25_function(c"facet", &[pg_sys::ANYELEMENTOID, pg_sys::INT4OID], false)),
    ]
}

/// `bitbm25.window_value(int, anyelement)`: the placeholder the window path's plan writes in place
/// of each window aggregate (its scan fills the value).
pub(crate) fn window_value_function() -> Option<pg_sys::Oid> {
    cached(c"window_value_function", || bitbm25_function(c"window_value", &[pg_sys::INT4OID, pg_sys::ANYELEMENTOID], false))
}
