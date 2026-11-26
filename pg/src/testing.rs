//! Test-only SQL and counters (features `pg_test` and `injection_points`).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use pgrx::prelude::*;

/// How often, in this backend, the planner hook saw a relation with a bitbm25 index.
static PLANNED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn planned() {
    PLANNED.fetch_add(1, Relaxed);
}

#[pg_schema]
mod bitbm25 {
    use super::*;

    #[pg_extern]
    fn test_planned() -> i64 {
        PLANNED.load(Relaxed) as i64
    }

    /// The index's metapage generation.
    #[pg_extern]
    fn test_generation(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::meta::read_meta(&rel).generation as i64
    }

    /// Adds one to the index's metapage generation (Generic WAL).
    #[pg_extern]
    fn test_bump_generation(index: pg_sys::Oid) {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) };
        crate::page::meta::update_meta(&rel, |m| m.generation += 1);
    }

    /// Runs the injection point `bitbm25-test-pause`, for the isolation smoke test.
    #[pg_extern]
    fn test_pause() {
        crate::inject::injection_point(c"bitbm25-test-pause");
    }
}
