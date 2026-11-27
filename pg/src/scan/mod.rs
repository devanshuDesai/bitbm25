//! The custom scan: planning (`plan`) and execution (`exec`, from Task 18).

pub(crate) mod count;
pub(crate) mod exec;
pub(crate) mod plan;

use pgrx::prelude::*;

/// The `==>` operator's oid, if the extension is installed in this database.
pub(crate) fn match_operator() -> Option<pg_sys::Oid> {
    // SAFETY: a catalog lookup by name; missing_ok makes it return InvalidOid.
    let oid = unsafe {
        let mut names = pgrx::PgList::<pg_sys::Node>::new();
        names.push(pg_sys::makeString(c"==>".as_ptr() as *mut _).cast());
        pg_sys::LookupOperName(std::ptr::null_mut(), names.as_ptr(), pg_sys::TEXTOID, pg_sys::TEXTOID, true, -1)
    };
    (oid != pg_sys::InvalidOid).then_some(oid)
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
