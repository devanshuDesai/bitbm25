//! The inserter's merge (write-path spec §4.3): with `merge_on_insert`, a statement whose rows
//! flushed an index merges once, at its end, in `aminsertcleanup`: one capped run of that index's
//! segments, planned and admitted under `maintenance_work_mem` (R14), and counted in this
//! backend's `backend_merges()` however it ends.

use std::cell::Cell;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::merge::{MergeGuard, Outcome, Planned, Reason};

/// What `aminsert` leaves in the statement's `IndexInfo.ii_AmCache` (allocated in `ii_Context`,
/// which lives as long as the statement's executor state, R5): whether a flush of the index
/// published during the statement.
#[repr(C)]
struct InsertState {
    flushed: bool,
}

/// `aminsert`, after its flush published: marks the statement's `IndexInfo`, so its cleanup
/// merges.
pub(crate) fn flushed(_index: &PgRelation, info: *mut pg_sys::IndexInfo) {
    if info.is_null() {
        return;
    }
    // SAFETY: the executor's IndexInfo for this index; ii_AmCache is the AM's, allocated in its
    // ii_Context.
    unsafe {
        if (*info).ii_AmCache.is_null() {
            (*info).ii_AmCache = pg_sys::MemoryContextAllocZero((*info).ii_Context, std::mem::size_of::<InsertState>());
        }
        (*(*info).ii_AmCache.cast::<InsertState>()).flushed = true;
    }
}

/// `aminsertcleanup`: the statement's merge, if one of its rows flushed the index and the index
/// merges on insert (§4.3). The state is taken first, so the merge runs at most once per
/// `IndexInfo` (a statement that opens the index twice, as a trigger's nested statement does,
/// cleans up each).
#[pg_guard]
pub(crate) unsafe extern "C-unwind" fn aminsertcleanup(index: pg_sys::Relation, info: *mut pg_sys::IndexInfo) {
    // SAFETY: the executor's IndexInfo for this index.
    let state = unsafe { std::mem::replace(&mut (*info).ii_AmCache, std::ptr::null_mut()) };
    // SAFETY: set by `flushed` to an InsertState, or null.
    if state.is_null() || !unsafe { (*state.cast::<InsertState>()).flushed } {
        return;
    }
    // SAFETY: the open index the executor passes.
    let index = unsafe { PgRelation::from_pg(index) };
    if !crate::options::merge_on_insert(&index) {
        return;
    }
    attempt(&index);
}

/// One attempt, its guards taken and released in R7's order: the attempt (which counts however it
/// ends), the merge lock, interrupts held off; then the attempt counted, the merge lock released,
/// interrupts resumed and checked.
fn attempt(index: &PgRelation) {
    let mut attempt = Attempt::arm();
    let Some(guard) = merge_guard(index) else {
        attempt.end(Outcome::SkippedBusy);
        return;
    };
    let held = HeldInterrupts::enter();
    let outcome = run(index, &mut attempt, &guard);
    attempt.end(outcome);
    drop(guard);
    drop(held);
    pgrx::check_for_interrupts();
}

/// The merge lock, tried without waiting (§4.3): a VACUUM or another inserter's merge holding it
/// skips this one. Test builds with `bitbm25.test_skip_merge_lock` take none.
fn merge_guard(index: &PgRelation) -> Option<MergeGuard<'_>> {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_SKIP_MERGE_LOCK.get() {
        crate::mutations::mark("bitbm25-mutation:test_skip_merge_lock");
        return Some(MergeGuard::bypassed(index));
    }
    crate::merge::merge_lock(index, false)
}

/// Steps 5–9: the metadata captured once, the plan, the merge.
fn run(index: &PgRelation, attempt: &mut Attempt, guard: &MergeGuard<'_>) -> Outcome {
    let meta = crate::page::meta::read_meta(index);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    if HeldInterrupts::pending() {
        return Outcome::Interrupted;
    }
    attempt.open_scope();
    let started = std::time::Instant::now();
    let (planned, prepared) = crate::merge::plan(index, &desc, &meta, crate::merge::budget(), HeldInterrupts::pending);
    attempt.plan_us = micros(started);
    match planned {
        Planned::Deferred(_) => Outcome::DeferredPlanning,
        Planned::Interrupted => Outcome::Interrupted,
        Planned::Runs { runs, admitted, limit, .. } => {
            for r in &runs {
                if let Some(why) = r.rejected {
                    attempt.left(why);
                }
            }
            match (admitted, prepared) {
                (Some((_, admission)), Some(p)) => crate::merge::merge_run(index, &desc, p, &admission, guard).0,
                _ if limit.is_some() => Outcome::DeferredPlanning,
                _ => Outcome::NoRun,
            }
        }
    }
}

fn micros(since: std::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

// ---- interrupts held off (R7) ----

/// Interrupts held off for the attempt (R7, RC-C1): a cancel arriving meanwhile is seen by the
/// attempt's own checks (`pending`), which leave the merge, and serviced after it, so no ERROR
/// unwinds through a half-made claim or publication. `enter` registers the extension's wait events
/// first (their registration is skipped under hold-off, M1).
pub(crate) struct HeldInterrupts {
    entry: u32,
}

impl HeldInterrupts {
    pub(crate) fn enter() -> HeldInterrupts {
        crate::cache::structure_wait_event();
        // SAFETY: this backend's hold-off count, raised as HOLD_INTERRUPTS does.
        unsafe {
            pg_sys::InterruptHoldoffCount += 1;
            HeldInterrupts { entry: pg_sys::InterruptHoldoffCount }
        }
    }

    /// A cancel, termination or transaction timeout is pending. A free function, so it is the
    /// engine's and the planner's `fn() -> bool` stop.
    pub(crate) fn pending() -> bool {
        // SAFETY: plain volatile reads of flags the signal handlers set.
        unsafe {
            std::ptr::read_volatile(&raw const pg_sys::QueryCancelPending) != 0
                || std::ptr::read_volatile(&raw const pg_sys::ProcDiePending) != 0
                || std::ptr::read_volatile(&raw const pg_sys::TransactionTimeoutPending) != 0
        }
    }
}

impl Drop for HeldInterrupts {
    fn drop(&mut self) {
        // Unwinding, the count is already Postgres's: errfinish zeroed it (elog.c).
        if std::thread::panicking() {
            return;
        }
        // SAFETY: this backend's hold-off count, lowered as RESUME_INTERRUPTS does.
        unsafe {
            assert_eq!(pg_sys::InterruptHoldoffCount, self.entry, "interrupts held off by the merge attempt are balanced");
            pg_sys::InterruptHoldoffCount -= 1;
        }
    }
}

// ---- the attempt and its counters ----

/// This backend's counters (`backend_merges()`): each attempt adds to them once, however it ends.
/// `attempts` is the sum of the nine outcomes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) attempts: u64,
    pub(crate) merges: u64,
    pub(crate) no_run: u64,
    pub(crate) deferred_planning: u64,
    pub(crate) skipped_busy: u64,
    pub(crate) output_over_cap: u64,
    pub(crate) interrupted: u64,
    pub(crate) publish_busy: u64,
    pub(crate) refused: u64,
    pub(crate) errored: u64,
    pub(crate) left_over_cap: u64,
    pub(crate) left_excluded: u64,
    pub(crate) left_barrier: u64,
    pub(crate) left_under_target: u64,
    pub(crate) left_singleton: u64,
    pub(crate) left_not_cached: u64,
    pub(crate) left_damaged: u64,
    pub(crate) left_over_budget: u64,
    pub(crate) release_deferred: u64,
    pub(crate) probes: u64,
    pub(crate) maps: u64,
    pub(crate) prepares: u64,
    pub(crate) examined_bytes: u64,
    pub(crate) extended_blocks: u64,
    pub(crate) publish_wait_us: u64,
    pub(crate) plan_us: u64,
}

thread_local! {
    static COUNTERS: Cell<Counters> = Cell::new(Counters::default());
}

/// This backend's counters now.
pub(crate) fn counters() -> Counters {
    COUNTERS.get()
}

/// One attempt, from `arm` to its Drop, which adds its counts to the backend's once, on every
/// exit: the outcome `end` set, or `errored` if an ERROR unwound through it.
pub(crate) struct Attempt {
    outcome: Option<Outcome>,
    left: Counters,
    plan_us: u64,
    scope: Scope,
    #[cfg(feature = "measure")]
    _who: crate::measure::WhoGuard,
}

/// The attempt's heap scope: none until planning opens it, so an attempt that ended before (or a
/// test's, which opens its own) reports none.
enum Scope {
    Unopened,
    #[cfg(feature = "measure")]
    Open(crate::measure::AttemptScope),
    #[cfg(not(feature = "measure"))]
    Open,
}

impl Attempt {
    pub(crate) fn arm() -> Attempt {
        Attempt {
            outcome: None,
            left: Counters::default(),
            plan_us: 0,
            scope: Scope::Unopened,
            #[cfg(feature = "measure")]
            _who: crate::measure::Who::Inserter.enter(),
        }
    }

    /// Opens the attempt's heap scope (step 6), once.
    pub(crate) fn open_scope(&mut self) {
        assert!(matches!(self.scope, Scope::Unopened), "the attempt's scope opens once");
        #[cfg(feature = "measure")]
        {
            self.scope = Scope::Open(crate::measure::AttemptScope::open());
        }
        #[cfg(not(feature = "measure"))]
        {
            self.scope = Scope::Open;
        }
    }

    /// A run planning left, for `why`.
    fn left(&mut self, why: Reason) {
        let c = &mut self.left;
        let n = match why {
            Reason::OverCap => &mut c.left_over_cap,
            Reason::Excluded => &mut c.left_excluded,
            Reason::Barrier => &mut c.left_barrier,
            Reason::UnderTarget => &mut c.left_under_target,
            Reason::Singleton => &mut c.left_singleton,
            Reason::NotCached => &mut c.left_not_cached,
            Reason::Damaged => &mut c.left_damaged,
            Reason::OverBudget => &mut c.left_over_budget,
        };
        *n += 1;
    }

    /// The attempt ended as `o`; dropping it counts.
    pub(crate) fn end(mut self, o: Outcome) {
        self.outcome = Some(o);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut c = COUNTERS.get();
        let a = &self.left;
        c.attempts += 1;
        let o = match self.outcome.unwrap_or(Outcome::Errored) {
            Outcome::Merged => &mut c.merges,
            Outcome::NoRun => &mut c.no_run,
            Outcome::DeferredPlanning => &mut c.deferred_planning,
            Outcome::SkippedBusy => &mut c.skipped_busy,
            Outcome::OutputOverCap => &mut c.output_over_cap,
            Outcome::Interrupted => &mut c.interrupted,
            Outcome::PublishBusy => &mut c.publish_busy,
            Outcome::Refused => &mut c.refused,
            Outcome::Errored => &mut c.errored,
        };
        *o += 1;
        c.left_over_cap += a.left_over_cap;
        c.left_excluded += a.left_excluded;
        c.left_barrier += a.left_barrier;
        c.left_under_target += a.left_under_target;
        c.left_singleton += a.left_singleton;
        c.left_not_cached += a.left_not_cached;
        c.left_damaged += a.left_damaged;
        c.left_over_budget += a.left_over_budget;
        c.plan_us = c.plan_us.saturating_add(self.plan_us);
        COUNTERS.set(c);
    }
}
