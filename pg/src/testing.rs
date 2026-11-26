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

    /// Runs the injection point `bitbm25-test-pause`, for the isolation smoke test.
    #[pg_extern]
    fn test_pause() {
        crate::inject::injection_point(c"bitbm25-test-pause");
    }
}
