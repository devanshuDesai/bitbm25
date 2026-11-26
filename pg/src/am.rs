//! The `bitbm25` index access method. A stub until the storage tasks: a build writes nothing,
//! inserts are dropped, and it offers no way to scan (all searching goes through the custom scan).

use pgrx::prelude::*;
use pgrx::PgList;

/// The handler Postgres calls for the access method's routine table.
#[pg_extern(sql = "
CREATE FUNCTION bitbm25_handler(internal) RETURNS index_am_handler
    PARALLEL SAFE IMMUTABLE STRICT LANGUAGE c AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
CREATE ACCESS METHOD bitbm25 TYPE INDEX HANDLER bitbm25_handler;
COMMENT ON ACCESS METHOD bitbm25 IS 'exact BM25 full-text search';
")]
pub(crate) fn bitbm25_handler(_fcinfo: pg_sys::FunctionCallInfo) -> PgBox<pg_sys::IndexAmRoutine> {
    // SAFETY: a zeroed node of the right tag, as makeNode makes it.
    let mut am = unsafe { PgBox::<pg_sys::IndexAmRoutine>::alloc_node(pg_sys::NodeTag::T_IndexAmRoutine) };
    am.amstrategies = 1;
    am.amsupport = 0;
    am.amcanorder = false;
    am.amcanorderbyop = false;
    am.amcanbackward = false;
    am.amcanunique = false;
    am.amcanmulticol = false;
    am.amoptionalkey = false;
    am.amsearcharray = false;
    am.amsearchnulls = false;
    am.amstorage = false;
    am.amclusterable = false;
    am.ampredlocks = false;
    am.amcanparallel = false;
    am.amcaninclude = false;
    am.amusemaintenanceworkmem = true;
    am.amkeytype = pg_sys::InvalidOid;

    am.ambuild = Some(ambuild);
    am.ambuildempty = Some(ambuildempty);
    am.aminsert = Some(aminsert);
    am.ambulkdelete = Some(ambulkdelete);
    am.amvacuumcleanup = Some(amvacuumcleanup);
    am.amcostestimate = Some(amcostestimate);
    am.amoptions = Some(amoptions);
    am.amvalidate = Some(amvalidate);
    am.ambeginscan = Some(ambeginscan);
    am.amrescan = Some(amrescan);
    am.amendscan = Some(amendscan);
    am.into_pg_boxed()
}

/// Whether `rel` has a bitbm25 index among the planner's indexes for it.
pub(crate) unsafe fn has_bitbm25_index(rel: *mut pg_sys::RelOptInfo) -> bool {
    let Some(am) = am_oid() else { return false };
    // SAFETY: the planner's list of IndexOptInfo for this relation.
    unsafe {
        let list = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist);
        let found = list.iter_ptr().any(|i| (*i).relam == am);
        found
    }
}

/// The access method's oid, if the extension is installed in this database.
fn am_oid() -> Option<pg_sys::Oid> {
    // SAFETY: a catalog lookup by name; missing_ok makes it return InvalidOid rather than error.
    let oid = unsafe { pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true) };
    (oid != pg_sys::InvalidOid).then_some(oid)
}

#[pg_guard]
unsafe extern "C-unwind" fn ambuild(_heap: pg_sys::Relation, _index: pg_sys::Relation, _info: *mut pg_sys::IndexInfo) -> *mut pg_sys::IndexBuildResult {
    // SAFETY: palloc0 of the result struct the caller frees with its memory context.
    let result = unsafe { PgBox::<pg_sys::IndexBuildResult>::alloc0() };
    result.into_pg()
}

#[pg_guard]
unsafe extern "C-unwind" fn ambuildempty(_index: pg_sys::Relation) {}

#[pg_guard]
unsafe extern "C-unwind" fn aminsert(
    _index: pg_sys::Relation,
    _values: *mut pg_sys::Datum,
    _isnull: *mut bool,
    _tid: pg_sys::ItemPointer,
    _heap: pg_sys::Relation,
    _unique: pg_sys::IndexUniqueCheck::Type,
    _index_unchanged: bool,
    _info: *mut pg_sys::IndexInfo,
) -> bool {
    false
}

#[pg_guard]
unsafe extern "C-unwind" fn ambulkdelete(
    _info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    _callback: pg_sys::IndexBulkDeleteCallback,
    _state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    stats
}

#[pg_guard]
unsafe extern "C-unwind" fn amvacuumcleanup(_info: *mut pg_sys::IndexVacuumInfo, stats: *mut pg_sys::IndexBulkDeleteResult) -> *mut pg_sys::IndexBulkDeleteResult {
    stats
}

/// No index path is ever chosen (the AM has neither amgettuple nor amgetbitmap); costs are set high
/// for completeness.
#[pg_guard]
unsafe extern "C-unwind" fn amcostestimate(
    _root: *mut pg_sys::PlannerInfo,
    _path: *mut pg_sys::IndexPath,
    _loop_count: f64,
    startup: *mut pg_sys::Cost,
    total: *mut pg_sys::Cost,
    selectivity: *mut pg_sys::Selectivity,
    correlation: *mut f64,
    pages: *mut f64,
) {
    // SAFETY: the planner passes valid out-pointers.
    unsafe {
        (*startup, *total, *selectivity, *correlation, *pages) = (1e10, 1e10, 1.0, 0.0, 0.0);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn amoptions(reloptions: pg_sys::Datum, validate: bool) -> *mut pg_sys::bytea {
    // SAFETY: Postgres's arguments, passed on.
    unsafe { crate::options::amoptions(reloptions, validate) }
}

#[pg_guard]
unsafe extern "C-unwind" fn amvalidate(_opclass: pg_sys::Oid) -> bool {
    true
}

#[pg_guard]
unsafe extern "C-unwind" fn ambeginscan(index: pg_sys::Relation, nkeys: std::ffi::c_int, norderbys: std::ffi::c_int) -> pg_sys::IndexScanDesc {
    // SAFETY: the generic scan descriptor; nothing reads it, as no index path is planned.
    unsafe { pg_sys::RelationGetIndexScan(index, nkeys, norderbys) }
}

#[pg_guard]
unsafe extern "C-unwind" fn amrescan(_scan: pg_sys::IndexScanDesc, _keys: pg_sys::ScanKey, _nkeys: std::ffi::c_int, _orderbys: pg_sys::ScanKey, _norderbys: std::ffi::c_int) {}

#[pg_guard]
unsafe extern "C-unwind" fn amendscan(_scan: pg_sys::IndexScanDesc) {}
