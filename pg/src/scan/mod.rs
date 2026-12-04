//! The custom scan: planning (`plan`) and execution (`exec`, from Task 18).

pub(crate) mod cost;
pub(crate) mod count;
pub(crate) mod exec;
pub(crate) mod matcher;
pub(crate) mod plan;
pub(crate) mod pred;

use std::ffi::CStr;

use pgrx::prelude::*;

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
pub(crate) fn match_operators() -> Option<MatchOps> {
    // SAFETY: catalog lookups that return InvalidOid for what isn't there.
    unsafe {
        let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
        if am == pg_sys::InvalidOid {
            return None;
        }
        let op = |ty: pg_sys::Oid| {
            let class = pg_sys::GetDefaultOpClass(ty, am);
            if class == pg_sys::InvalidOid {
                return pg_sys::InvalidOid;
            }
            pg_sys::get_opfamily_member(pg_sys::get_opclass_family(class), ty, pg_sys::TEXTOID, 1)
        };
        let text = op(pg_sys::TEXTOID);
        (text != pg_sys::InvalidOid).then(|| MatchOps([text, op(pg_sys::TEXTARRAYOID)]))
    }
}

/// `bitbm25.score(tid)`'s oid; None for a role that may not use schema bitbm25 (it cannot call
/// the function, and the qualified lookup would raise "permission denied" for its every query).
pub(crate) fn score_function() -> Option<pg_sys::Oid> {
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
    bitbm25_function(c"score_bound", &[pg_sys::TIDOID, pg_sys::INT8OID], true)
}

/// `bitbm25.leaf(bigint, int)`: a `==>`'s per-row value from its scan. The planner writes it into
/// the scan's quals whatever the role (a plan's function calls need EXECUTE, not schema USAGE), so
/// it's looked up without a USAGE check.
pub(crate) fn leaf_function() -> Option<pg_sys::Oid> {
    bitbm25_function(c"leaf", &[pg_sys::INT8OID, pg_sys::INT4OID], false)
}
