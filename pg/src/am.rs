//! The `bitbm25` index access method: builds, inserts and VACUUM. It offers no way to scan (all
//! searching goes through the custom scan).

use pgrx::prelude::*;
use pgrx::{PgList, PgMemoryContexts, PgRelation};
use crate::scan::Elements;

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
    am.amsupport = 1;
    am.amoptsprocnum = 1;
    am.amcanorder = false;
    am.amcanorderbyop = false;
    am.amcanbackward = false;
    am.amcanunique = false;
    am.amcanmulticol = true;
    am.amoptionalkey = false;
    am.amsearcharray = false;
    am.amsearchnulls = false;
    am.amstorage = false;
    am.amclusterable = false;
    am.ampredlocks = false;
    am.amcanparallel = false;
    am.amcanbuildparallel = true;
    am.amcaninclude = false;
    am.amusemaintenanceworkmem = true;
    am.amkeytype = pg_sys::InvalidOid;

    am.ambuild = Some(ambuild);
    am.ambuildempty = Some(ambuildempty);
    am.ambuildphasename = Some(crate::build::ambuildphasename);
    am.aminsert = Some(aminsert);
    am.aminsertcleanup = Some(crate::insert_merge::aminsertcleanup);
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

/// Test-only: build any shape (`bitbm25.test_allow_any_shape`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static ALLOW_ANY_SHAPE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Refuses, before any datum is read, an index shape the code can't read yet: today one key
/// column of a text-like type (text, varchar, citext: binary-coercible to text). The opclasses
/// accept more (keyword, typed, jsonb, arrays, several columns); each refusal is lifted by the
/// task that reads that shape.
pub(crate) fn check_shape(index: pg_sys::Relation) {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if ALLOW_ANY_SHAPE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // SAFETY: an open index's catalog row and tuple descriptor.
    unsafe {
        if (*(*index).rd_index).indnatts != 1 {
            crate::diag::Diag::new("column-type-not-yet-supported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25 indexes on more than one column are not supported yet")
                .hint("Index one text column per bitbm25 index for now.")
                .raise();
        }
        let desc = pgrx::PgTupleDesc::from_pg_unchecked((*index).rd_att);
        let a = desc.get(0).expect("one key column");
        let t = a.atttypid;
        if t != pg_sys::TEXTOID && t != pg_sys::VARCHAROID && !pg_sys::IsBinaryCoercible(t, pg_sys::TEXTOID) {
            let name = a.name();
            let ty = std::ffi::CStr::from_ptr(pg_sys::format_type_be(t)).to_string_lossy();
            crate::diag::Diag::new("column-type-not-yet-supported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("bitbm25 indexes don't cover column \"{name}\" of type {ty} yet"))
                .hint("Index a text column, or an expression that returns text.")
                .raise();
        }
    }
}

/// Whether `rel` has a bitbm25 index among the planner's indexes for it.
pub(crate) unsafe fn has_bitbm25_index(rel: *mut pg_sys::RelOptInfo) -> bool {
    let Some(am) = am_oid() else { return false };
    // SAFETY: the planner's list of IndexOptInfo for this relation.
    unsafe {
        let list = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist);
        let found = list.ptrs().any(|i| (*i).relam == am);
        found
    }
}

/// The access method's oid, if the extension is installed in this database.
fn am_oid() -> Option<pg_sys::Oid> {
    let oid = bitbm25_am();
    (oid != pg_sys::InvalidOid).then_some(oid)
}

/// `bitbm25_am`'s answer while pg_am is unchanged, plus 1; 0: not looked up. (Not a thread-local, whose
/// address a library has to ask for.)
static AM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
thread_local! {
    static AM_CALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The access method's oid, if `bitbm25_am` has it already.
#[inline]
pub(crate) fn known_am() -> Option<pg_sys::Oid> {
    AM.load(std::sync::atomic::Ordering::Relaxed).checked_sub(1).map(|am| pg_sys::Oid::from(am as u32))
}

#[pg_guard]
unsafe extern "C-unwind" fn am_invalidated(_arg: pg_sys::Datum, _cacheid: std::ffi::c_int, _hash: u32) {
    AM.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// The bitbm25 access method's oid (InvalidOid if the extension isn't installed here), looked up
/// once and kept until any pg_am invalidation (the extension dropped or made again, a cache reset)
/// clears it: the planner asks several times a plan, and those catalog-cache searches by name
/// cost planning about 2% (Task 22's gate).
pub(crate) fn bitbm25_am() -> pg_sys::Oid {
    if let Some(am) = known_am() {
        return am;
    }
    if !AM_CALLBACK.with(|c| c.replace(true)) {
        // SAFETY: registered once per backend; the callback only clears the cell.
        unsafe { pg_sys::CacheRegisterSyscacheCallback(pg_sys::SysCacheIdentifier::AMOID as i32, Some(am_invalidated), pg_sys::Datum::from(0)) };
    }
    // SAFETY: a catalog lookup by name; missing_ok makes it return InvalidOid rather than error.
    let am = unsafe { pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true) };
    AM.store(u64::from(am.to_u32()) + 1, std::sync::atomic::Ordering::Relaxed);
    am
}


#[pg_guard]
unsafe extern "C-unwind" fn ambuild(heap: pg_sys::Relation, index: pg_sys::Relation, info: *mut pg_sys::IndexInfo) -> *mut pg_sys::IndexBuildResult {
    crate::upgrade::check(index);
    // SAFETY: the index being built, open for us; the result is palloc0'd for the caller.
    unsafe {
        // The scan, the count and VACUUM read the table's pages and visibility map as the heap's
        // (amcheck's rule, and its check): every build goes through here, a table rewrite's too.
        if (*(*heap).rd_rel).relam != pg_sys::HEAP_TABLE_AM_OID {
crate::diag::Diag::new("table-access-method", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "bitbm25 indexes are only supported on tables that use the heap access method")
                .hint("Index a heap table (the default table access method).")
                .raise();
        }
        let index = PgRelation::from_pg(index);
        // the descriptor first (it refuses what bitbm25 can't cover), then an empty index; the
        // build publishes the descriptor once its pre-pass has decided it
        let desc = crate::descriptor::fresh(&index);
        crate::page::meta::init_meta(&index, &crate::page::meta::fresh());
        let (heap_tuples, rows) = crate::build::build(heap, &index, info, desc);
        let mut result = PgBox::<pg_sys::IndexBuildResult>::alloc0();
        (result.heap_tuples, result.index_tuples) = (heap_tuples, rows as f64);
        result.into_pg()
    }
}

/// An unlogged index's init fork: an empty, valid metapage, written and logged by the bulk writer.
#[pg_guard]
unsafe extern "C-unwind" fn ambuildempty(index: pg_sys::Relation) {
    crate::upgrade::check(index);
    // SAFETY: the init fork of an index being created, written through Postgres's bulk writer.
    unsafe {
        // the metapage at block 0 and the descriptor's chain from block 1, as `ambuild` would
        // leave an empty index
        let rel = PgRelation::from_pg(index);
        let bytes = crate::descriptor::fresh(&rel).encode();
        let pages = bytes.len().div_ceil(crate::page::CAPACITY).max(1) as u32;
        let mut meta = crate::page::meta::fresh();
        meta.schema = crate::page::chain::ChainRef { first: 1, chain_id: meta.next_chain_id, bytes: bytes.len() as u64, pages };
        meta.next_chain_id += 1;
        meta.blocks = 1 + pages;
        let page = crate::page::meta::page_bytes(&meta);
        let state = pg_sys::smgr_bulk_start_rel(index, pg_sys::ForkNumber::INIT_FORKNUM);
        let buf = pg_sys::smgr_bulk_get_buf(state);
        std::ptr::copy_nonoverlapping(page.as_ptr(), buf.cast::<u8>(), page.len());
        pg_sys::smgr_bulk_write(state, 0, buf, true);
        let mut bulk = crate::page::chain::Bulk { state, next: 1 };
        let mut w = crate::page::chain::ChainWriter::new(&rel, crate::page::stamp::Kind::Schema, meta.schema.chain_id, crate::page::chain::WriteMode::Bulk(&mut bulk));
        std::io::Write::write_all(&mut w, &bytes).expect("writing pages");
        let (chain, _, _) = w.finish().expect("writing pages");
        assert_eq!(chain, meta.schema, "the descriptor's chain is where the metapage says");
        pg_sys::smgr_bulk_finish(state);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn aminsert(
    index: pg_sys::Relation,
    values: *mut pg_sys::Datum,
    isnull: *mut bool,
    tid: pg_sys::ItemPointer,
    _heap: pg_sys::Relation,
    _unique: pg_sys::IndexUniqueCheck::Type,
    _index_unchanged: bool,
    info: *mut pg_sys::IndexInfo,
) -> bool {
    crate::upgrade::check(index);
    // SAFETY: Postgres's arguments for one row: the index, its key columns, the row's TID.
    unsafe {
        let index = PgRelation::from_pg(index);
        // Converted in a context of its own, freed here: detoasted copies would otherwise live as
        // long as the caller's statement.
        let cx = PgMemoryContexts::new("bitbm25 insert");
        let pending = PgMemoryContexts::For(cx.value()).switch_to(|_| {
            let types = crate::row::key_types(&index);
            let mut desc = crate::descriptor::read_descriptor(&index, &crate::page::meta::read_meta_writing(&index));
            let mut row = crate::row::OwnedRow::from_datums(&desc, values, isnull, &types);
            if !row.new_paths.is_empty() {
                crate::inject::injection_point(c"bitbm25-discover-before-lock");
                desc = crate::descriptor::extend(&index, &row.new_paths);
                row = crate::row::OwnedRow::from_datums(&desc, values, isnull, &types);
            }
            // analyzed (or, raw, checked against the position limits) under the final descriptor
            row.is_indexed(&desc).then(|| crate::pending::append(&index, *tid, &row, &desc, crate::options::pending_analyzed(&index)))
        });
        drop(cx);
        if let Some(pending) = pending {
            if crate::pending::maybe_flush(&index, &pending) {
                crate::insert_merge::flushed(&index, info);
            }
        }
    }
    false
}

#[pg_guard]
unsafe extern "C-unwind" fn ambulkdelete(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments, passed on.
    unsafe {
        crate::upgrade::check((*info).index);
        crate::vacuum::bulk_delete(info, stats, callback, state)
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn amvacuumcleanup(info: *mut pg_sys::IndexVacuumInfo, stats: *mut pg_sys::IndexBulkDeleteResult) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments, passed on.
    unsafe {
        // ANALYZE alone writes nothing (`vacuum::cleanup` returns at once), so it isn't checked
        if !(*info).analyze_only {
            crate::upgrade::check((*info).index);
        }
        crate::vacuum::cleanup(info, stats)
    }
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

/// The index `oid` names, locked for reading; an error unless it is a bitbm25 index, checked before
/// any page of it is read (the SQL functions that take an index name call this).
pub(crate) fn open_bitbm25_index(oid: pg_sys::Oid) -> PgRelation {
    // SAFETY: relation_open raises its own error for an oid that names nothing.
    let rel = unsafe { PgRelation::with_lock(oid, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
    // SAFETY: the open relation's catalog row.
    let ours = unsafe {
        let form = (*rel.as_ptr()).rd_rel;
        (*form).relkind == pg_sys::RELKIND_INDEX as std::ffi::c_char && (*form).relam == pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), false)
    };
    if !ours {
crate::diag::Diag::new("not-a-bitbm25-index", PgSqlErrorCode::ERRCODE_WRONG_OBJECT_TYPE, format!("\"{}\" is not a bitbm25 index", rel.name()))
            .hint("Pass a bitbm25 index; list them with SELECT indexrelid::regclass FROM pg_index JOIN pg_class c ON c.oid = indexrelid JOIN pg_am a ON a.oid = c.relam WHERE a.amname = 'bitbm25'.")
            .raise();
    }
    rel
}
