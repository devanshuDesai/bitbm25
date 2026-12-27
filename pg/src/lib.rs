//! pg_bitbm25: an exact-BM25 index access method for Postgres, on the bitbm25 engine contract
//! (`docs/superpowers/specs/2026-11-20-postgres-extension-design.md`).
//!
//! The library loads when a backend first opens a bitbm25 index, which planning does before it
//! builds paths, so `_PG_init` installs the planner hooks in time for that same planning (spec
//! "Loading"). Each hook calls the one installed before it first, as pg_search's do.

use pgrx::prelude::*;

/// R14's AM sites (A1 to A6): `let _site = am_site!(A3);` holds the class's site open while it
/// lives, in measure builds; nothing in the others. The heap the site holds above the level it
/// began at is the class's measured peak (`measure::site`).
#[cfg(feature = "measure")]
macro_rules! am_site {
    ($class:ident) => {
        crate::measure::site(crate::measure::Am::$class)
    };
}
#[cfg(not(feature = "measure"))]
macro_rules! am_site {
    ($class:ident) => {
        crate::NoSite
    };
}

/// What `am_site!` is without the `measure` feature: nothing, but a value that drops, so a site
/// closed with `drop` is no call on a unit.
#[cfg(not(feature = "measure"))]
pub(crate) struct NoSite;

#[cfg(not(feature = "measure"))]
impl Drop for NoSite {
    fn drop(&mut self) {}
}

mod am;
mod build;
mod descriptor;
mod facet;
#[cfg(any(test, feature = "pg_test"))]
mod descriptor_tests;
mod diag;
#[cfg(any(test, feature = "pg_test"))]
mod diag_tests;
#[cfg(any(test, feature = "pg_test"))]
mod count_tests;
#[cfg(any(test, feature = "pg_test"))]
mod covering_tests;
#[cfg(any(test, feature = "pg_test"))]
mod exec_tests;
#[cfg(any(test, feature = "pg_test"))]
mod build_tests;
mod functions;
#[cfg(any(test, feature = "pg_test"))]
mod functions_tests;
#[cfg(any(test, feature = "pg_test"))]
mod shape_tests;
mod ids;
mod inspect;
#[cfg(feature = "measure")]
mod maintenance;
#[cfg(feature = "measure")]
mod measure;
#[cfg(feature = "measure")]
mod scratch_server;
mod merge;
mod insert_merge;
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
mod mutations;
mod inject;
mod options;
mod pending;
mod row;
#[cfg(any(test, feature = "pg_test"))]
mod row_tests;
#[cfg(any(test, feature = "pg_test"))]
mod pending_tests;
#[cfg(any(test, feature = "pg_test"))]
mod pending2_tests;
#[cfg(any(test, feature = "pg_test"))]
mod plan_tests;
#[cfg(any(test, feature = "pg_test"))]
mod plan7_tests;
#[cfg(any(test, feature = "pg_test"))]
mod query_shape_tests;
#[cfg(any(test, feature = "pg_test"))]
mod outside_tests;
#[cfg(any(test, feature = "pg_test"))]
mod elsewhere_tests;
#[cfg(any(test, feature = "pg_test"))]
mod tree_tests;
mod page;
#[cfg(any(test, feature = "pg_test"))]
mod options_tests;
#[cfg(any(test, feature = "pg_test"))]
mod parallel_tests;
#[cfg(any(test, feature = "pg_test"))]
mod partition_by_tests;
#[cfg(any(test, feature = "pg_test"))]
mod partition_tests;
mod scale;
#[cfg(any(test, feature = "pg_test"))]
mod scale_build_tests;
mod scan;
mod scratch;
mod sql;
mod synonyms;
mod tinql;
#[cfg(any(test, feature = "pg_test"))]
mod tinql_tests;
mod upgrade;
#[cfg(any(test, feature = "pg_test"))]
mod scale_tests;
mod vacuum;
#[cfg(any(test, feature = "pg_test"))]
mod vacuum_tests;
#[cfg(any(test, feature = "pg_test"))]
mod merge_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_limits_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_claims_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_errors_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_select_tests;
#[cfg(any(test, feature = "pg_test"))]
mod insert_merge_scope_tests;
mod verify;
mod view;
#[cfg(any(test, feature = "pg_test"))]
mod view_tests;
mod cache;
#[cfg(any(test, feature = "pg_test"))]
mod cache_tests;
#[cfg(any(test, feature = "pg_test"))]
mod test_helpers;
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
mod testing;
#[cfg(any(test, feature = "pg_test"))]
mod write_path_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod maintenance_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod insert_merge_trace_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod measure_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod scratch_server_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod insert_merge_pruned_tests;
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
mod recovery_tests;
#[cfg(any(test, feature = "pg_test"))]
mod merge_twin_tests;
#[cfg(any(test, feature = "pg_test"))]
mod block_access_tests;

/// The test harness's allocator: the system's, noting each thread's largest single request, so a
/// decoder test can show a corrupt count is refused before anything is sized by it (task 2 review,
/// Important 3). The harness process only; the extension never has it.
#[cfg(test)]
pub(crate) mod alloc_probe {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static BIGGEST: Cell<usize> = const { Cell::new(0) };
    }

    struct Probe;

    fn note(bytes: usize) {
        let _ = BIGGEST.try_with(|b| b.set(b.get().max(bytes)));
    }

    // SAFETY: the system allocator's calls, unchanged; `note` neither allocates nor unwinds.
    unsafe impl GlobalAlloc for Probe {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            note(l.size());
            unsafe { System.alloc(l) }
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            note(l.size());
            unsafe { System.alloc_zeroed(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
            note(size);
            unsafe { System.realloc(p, l, size) }
        }
    }

    #[global_allocator]
    static PROBE: Probe = Probe;

    /// `f`'s result (Err: the message and code of the error it raised) and the largest single
    /// allocation this thread asked for while it ran.
    pub(crate) fn raised<T>(f: impl FnOnce() -> T) -> (Result<T, (String, pgrx::PgSqlErrorCode)>, usize) {
        BIGGEST.with(|b| b.set(0));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| match p.downcast_ref::<crate::diag::Diag>() {
            Some(e) => (e.message().to_string(), e.code()),
            None => (format!("a panic: {:?}", p.downcast_ref::<String>().map(String::as_str).or(p.downcast_ref::<&str>().copied())), pgrx::PgSqlErrorCode::ERRCODE_INTERNAL_ERROR),
        });
        (r, BIGGEST.with(Cell::get))
    }
}

::pgrx::pg_module_magic!(name, version);

static mut PREV_GET_RELATION_INFO: pg_sys::get_relation_info_hook_type = None;
static mut PREV_SET_REL_PATHLIST: pg_sys::set_rel_pathlist_hook_type = None;
static mut PREV_CREATE_UPPER_PATHS: pg_sys::create_upper_paths_hook_type = None;

#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    options::register();
    scan::plan::register();
    scan::count::register();
    scan::plan::register_gucs();
    facet::register_guc();
    functions::register_guc();
    tinql::register_gucs();
    scan::shape::register_gucs();
    scale::register_gucs();
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    mutations::register_gucs();
    #[cfg(feature = "measure")]
    measure::register_gucs();
    // every bitbm25 setting is defined above: a misspelt one is an error, not a silent no-op
    // SAFETY: a static NUL-terminated prefix, in _PG_init after the definitions.
    unsafe { pg_sys::MarkGUCPrefixReserved(c"bitbm25".as_ptr()) };
    // SAFETY: _PG_init runs once per backend, before any planning that could call the hooks.
    unsafe {
        PREV_GET_RELATION_INFO = pg_sys::get_relation_info_hook;
        pg_sys::get_relation_info_hook = Some(get_relation_info);
        PREV_SET_REL_PATHLIST = pg_sys::set_rel_pathlist_hook;
        pg_sys::set_rel_pathlist_hook = Some(set_rel_pathlist);
        PREV_CREATE_UPPER_PATHS = pg_sys::create_upper_paths_hook;
        pg_sys::create_upper_paths_hook = Some(create_upper_paths);
    }
    // last: the library is fully loaded whatever the segment's attach does (measure builds: the
    // server-wide scratch meter counts from before this process can write scratch)
    #[cfg(feature = "measure")]
    scratch_server::install();
}

/// The planner's hook once it has read a relation's indexes, before it builds anything from the
/// statement: each `==>` outside WHERE and ON is bound to its index (`shape::bind_outside`). It runs for
/// each table of every statement, so what tells most of them apart is read without pgrx's guard.
unsafe extern "C-unwind" fn get_relation_info(root: *mut pg_sys::PlannerInfo, table: pg_sys::Oid, inhparent: bool, rel: *mut pg_sys::RelOptInfo) {
    #[pg_guard]
    unsafe extern "C-unwind" fn bind(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) {
        // SAFETY: as below.
        unsafe { scan::shape::bind_outside(root, rel) }
    }
    // SAFETY: as below. An error of the hook before ours passes over this frame, which holds nothing.
    unsafe {
        if let Some(prev) = PREV_GET_RELATION_INFO {
            prev(root, table, inhparent, rel);
        }
        if scan::shape::may_hold(root, rel) {
            bind(root, rel);
        }
    }
}

/// The planner's hook for a base relation's paths. For now it only notes relations with a bitbm25
/// index (the scan's paths come in Task 17).
#[pg_guard]
unsafe extern "C-unwind" fn set_rel_pathlist(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rti: pg_sys::Index, rte: *mut pg_sys::RangeTblEntry) {
    // SAFETY: the planner passes valid pointers; the previous hook is called as it would have been.
    unsafe {
        if let Some(prev) = PREV_SET_REL_PATHLIST {
            prev(root, rel, rti, rte);
        }
        scan::plan::set_rel_pathlist(root, rel, rte);
        if am::has_bitbm25_index(rel) {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            testing::planned();
        }
    }
}

/// The planner's hook for upper relations: aggregates and window aggregates in the index.
#[pg_guard]
unsafe extern "C-unwind" fn create_upper_paths(
    root: *mut pg_sys::PlannerInfo,
    stage: pg_sys::UpperRelationKind::Type,
    input: *mut pg_sys::RelOptInfo,
    output: *mut pg_sys::RelOptInfo,
    extra: *mut std::ffi::c_void,
) {
    // SAFETY: as above.
    unsafe {
        if let Some(prev) = PREV_CREATE_UPPER_PATHS {
            prev(root, stage, input, output, extra);
        }
        match stage {
            pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG => scan::agg::create_group_paths(root, input, output),
            pg_sys::UpperRelationKind::UPPERREL_WINDOW => scan::agg::create_window_paths(root, input, output),
            _ => {}
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use pgrx::prelude::*;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    static CALLED: AtomicBool = AtomicBool::new(false);

    #[pg_guard]
    unsafe extern "C-unwind" fn recorder(_root: *mut pg_sys::PlannerInfo, _rel: *mut pg_sys::RelOptInfo, _rti: pg_sys::Index, _rte: *mut pg_sys::RangeTblEntry) {
        CALLED.store(true, Relaxed);
    }

    /// Another extension's hook, installed before ours, still runs (spec "Hooks chain").
    #[pg_test]
    fn previous_hooks_still_called() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX ON t USING bitbm25 (body);").unwrap();
        // SAFETY: test-only: our hook's saved predecessor is swapped for the recorder, then restored.
        let saved = unsafe { std::mem::replace(&mut *std::ptr::addr_of_mut!(super::PREV_SET_REL_PATHLIST), Some(recorder)) };
        CALLED.store(false, Relaxed);
        let planned = Spi::run("EXPLAIN SELECT * FROM t WHERE body ==> 'a'");
        unsafe { *std::ptr::addr_of_mut!(super::PREV_SET_REL_PATHLIST) = saved };
        planned.unwrap();
        assert!(CALLED.load(Relaxed), "the hook installed before ours was not called");
    }
}

/// Required by `cargo pgrx test`.
#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {}

    /// Worker slots for every parallel worker the tests running at once on the one server may
    /// plan: the runner's threads (one per core) times the 4 a test plans at most, and 8 to spare.
    /// Fewer, a Gather's workers depended on its neighbours: with 8, then 32 on 10 cores,
    /// `parallel_tests` saw no worker launched (W9; `worker_slots_cover_every_test_thread`).
    pub fn postgresql_conf_options() -> Vec<&'static str> {
        let slots = std::thread::available_parallelism().map_or(1, |n| n.get()) * 4 + 8;
        vec![format!("max_worker_processes = {slots}").leak(), format!("max_parallel_workers = {slots}").leak()]
    }
}
