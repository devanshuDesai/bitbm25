//! The custom scan: planning (`plan`) and execution (`exec`, from Task 18).

pub(crate) mod count;
pub(crate) mod exec;
pub(crate) mod plan;
pub(crate) mod pred;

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
