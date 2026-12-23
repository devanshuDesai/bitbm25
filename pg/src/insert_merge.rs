//! The inserter's merge (write-path spec §4.3): with `merge_on_insert`, a statement whose rows
//! flushed an index merges once, at its end, in `aminsertcleanup`: one capped run of that index's
//! segments, planned and admitted under `maintenance_work_mem` (R14), and counted in this
//! backend's `backend_merges()` however it ends.

use std::cell::Cell;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache::{DirSync, Draft, Installed, Teed, WalFlushed};
use crate::merge::{assemble_failure, Admission, AssembleFailure, MergeGuard, Outcome, PlanStats, Planned, Prepared, Reason};
use crate::page::alloc::{try_claim, Claim, NoClaim, Points, Progress, Released, TakeId};
use crate::page::chain::{ChainRef, ChainWriter};
use crate::page::manifest::{Delta, SegmentEntry, StructureGuard, Swapped, Waiter};
use crate::page::stamp::Kind;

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
pub(crate) fn attempt(index: &PgRelation) {
    let mut attempt = Attempt::arm(index);
    // test builds: an ERROR right after the attempt is armed, which counts it `errored` (RC-I8)
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::error_in_cleanup(index);
    let Some(guard) = merge_guard(index) else {
        attempt.end(Outcome::SkippedBusy);
        return;
    };
    let held = HeldInterrupts::enter();
    let outcome = run(index, &mut attempt, &held, &guard);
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

/// Steps 5–9: the metadata captured once, the plan, the merge. The descriptor and its engine
/// schema come only from this backend's caches: the attempt reads, decodes and builds neither,
/// since none of that is admitted (finding 1). Both are warm whenever this backend's own rows
/// used the current descriptor (each row's analysis builds its schema, `with_row_analyzer`); a
/// descriptor another backend published since is cold, and the merge waits for a later statement.
fn run(index: &PgRelation, attempt: &mut Attempt, held: &HeldInterrupts, guard: &MergeGuard<'_>) -> Outcome {
    let meta = crate::page::meta::read_meta(index);
    #[cfg(feature = "measure")]
    {
        attempt.planned = (meta.generation, meta.manifest.bytes);
    }
    let budget = crate::merge::budget();
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        let r = &mut attempt.rec;
        (r.budget, r.generation, r.manifest_bytes, r.next_chain_id) = (budget, meta.generation, meta.manifest.bytes, meta.next_chain_id);
    }
    let Some(desc) = crate::descriptor::cached_descriptor(index, &meta) else { return Outcome::DeferredPlanning };
    if crate::descriptor::cached_engine_schema(&desc).is_none() {
        return Outcome::DeferredPlanning;
    }
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("descriptor");
    if HeldInterrupts::pending() {
        return Outcome::Interrupted;
    }
    attempt.open_scope();
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::reach("planning");
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    let credit = !crate::mutations::skip_pruned_credit();
    let started = std::time::Instant::now();
    // pruning's credit goes to the attempt's scope (RC-I11); the closure holds two of the attempt's
    // fields, not the attempt, so planning's counts (`stats`) stay borrowed beside it
    let (planned, prepared) = crate::merge::plan(index, &desc, &meta, budget, HeldInterrupts::pending, &mut attempt.stats, &mut |freed| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            attempt.rec.pruned = i64::try_from(freed).unwrap_or(i64::MAX);
            attempt.rec.pruned_calls += 1;
            if !credit {
                return;
            }
        }
        attempt.scope.pruned(freed);
    });
    attempt.plan_us = micros(started);
    match planned {
        Planned::Deferred(_r) => {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            {
                use crate::merge::PlanningRefused as P;
                let (kind, need) = match _r {
                    P::OverBudget { need, .. } => ("planning-floor", need),
                    P::Header { need, .. } => ("header", need),
                    P::Slots { need, .. } => ("slot-growth", need),
                    P::Rejections { need, .. } => ("rejection-growth", need),
                    P::ManifestTooLarge { .. } => ("manifest-too-large", None),
                    P::Stamp => ("", None),
                };
                (attempt.stats.record.refusal, attempt.stats.record.need) = (kind, need);
            }
            Outcome::DeferredPlanning
        }
        Planned::Interrupted => Outcome::Interrupted,
        Planned::Runs { admitted, limit, .. } => {
            match (admitted, prepared) {
                (Some((_, admission)), Some(p)) => {
                    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                    {
                        attempt.rec.admitted = Some(admission.clone());
                    }
                    merge_run(index, p, &admission, held, guard, attempt)
                }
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
        #[cfg(feature = "measure")]
        crate::measure::gap_check();
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        if crate::mutations::stop_after_reached() {
            crate::mutations::saw_stop();
            return true;
        }
        // SAFETY: plain volatile reads of flags the signal handlers set.
        let p = unsafe {
            std::ptr::read_volatile(&raw const pg_sys::QueryCancelPending) != 0
                || std::ptr::read_volatile(&raw const pg_sys::ProcDiePending) != 0
                || std::ptr::read_volatile(&raw const pg_sys::TransactionTimeoutPending) != 0
        };
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        if p {
            crate::mutations::saw_stop();
        }
        p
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
            assert_eq!(std::ptr::read(&raw const pg_sys::InterruptHoldoffCount), self.entry, "interrupts held off by the merge attempt are balanced");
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

impl Counters {
    const ZERO: Counters = Counters {
        attempts: 0,
        merges: 0,
        no_run: 0,
        deferred_planning: 0,
        skipped_busy: 0,
        output_over_cap: 0,
        interrupted: 0,
        publish_busy: 0,
        refused: 0,
        errored: 0,
        left_over_cap: 0,
        left_excluded: 0,
        left_barrier: 0,
        left_under_target: 0,
        left_singleton: 0,
        left_not_cached: 0,
        left_damaged: 0,
        left_over_budget: 0,
        release_deferred: 0,
        probes: 0,
        maps: 0,
        prepares: 0,
        examined_bytes: 0,
        extended_blocks: 0,
        publish_wait_us: 0,
        plan_us: 0,
    };

    /// The counter of outcome `o`.
    fn outcome(&mut self, o: Outcome) -> &mut u64 {
        match o {
            Outcome::Merged => &mut self.merges,
            Outcome::NoRun => &mut self.no_run,
            Outcome::DeferredPlanning => &mut self.deferred_planning,
            Outcome::SkippedBusy => &mut self.skipped_busy,
            Outcome::OutputOverCap => &mut self.output_over_cap,
            Outcome::Interrupted => &mut self.interrupted,
            Outcome::PublishBusy => &mut self.publish_busy,
            Outcome::Refused => &mut self.refused,
            Outcome::Errored => &mut self.errored,
        }
    }
}

thread_local! {
    // const-initialized: `commit` reads and writes it in a swap's `on_commit`, which allocates nothing
    static COUNTERS: Cell<Counters> = const { Cell::new(Counters::ZERO) };
}

/// This backend's counters now.
pub(crate) fn counters() -> Counters {
    COUNTERS.get()
}

/// One attempt, from `arm` to its Drop. Every counter has one producer on every exit (I6):
/// - `commit(o)` runs in the swap's `on_commit` and adds `attempts` and `o` (merged or refused);
/// - Drop adds the rest once, from what the attempt accumulated in place: the outcome `end` set
///   (or `errored`, if neither `end` nor `commit` ran), the runs planning left, the timings, the
///   blocks its claim extended, and `release_deferred` if a claim is still outstanding.
///
/// So an ERROR after `commit` still adds the planning counts and timings, once. The recorder
/// (`progress`) and Drop touch only cells and the thread-local counters: neither can raise.
pub(crate) struct Attempt {
    outcome: Option<Outcome>,
    /// What the swap published as (merged or refused), counted in `on_commit`.
    committed: Option<Outcome>,
    /// A hold recorded pages that no swap has published and no release has given back.
    outstanding: Cell<bool>,
    /// The chain id a claim took (I5).
    took: Cell<Option<u64>>,
    extended: Cell<u64>,
    /// Planning's counts, updated in place by `plan`, so an early end or an ERROR keeps them.
    stats: PlanStats,
    plan_us: u64,
    publish_wait_us: u64,
    scope: Scope,
    /// What the attempt claimed, for Task 9's tests (`merge_run_taken`).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    claimed: crate::page::alloc::Runs,
    #[cfg(feature = "measure")]
    _who: crate::measure::ClaimantGuard,
    /// Measure builds: the index (for the trace's lines) and the generation and manifest size
    /// planning read at its metadata capture, which the trace reports, never reread.
    #[cfg(feature = "measure")]
    index: u32,
    #[cfg(feature = "measure")]
    planned: (u64, u64),
    /// Test builds: what `test_last_merge` shows that planning doesn't record.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    rec: Rec,
}

/// Test builds: the attempt's own capture for its record (step 5's metadata, the budget, the
/// admitted run, the output's length, the claim's statistics and each locked admission check).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Default)]
struct Rec {
    budget: u64,
    generation: u64,
    manifest_bytes: u64,
    next_chain_id: u64,
    admitted: Option<Admission>,
    output_bytes: u64,
    /// What planning's pruning freed, as `plan` reported it, and how many times it did.
    pruned: i64,
    pruned_calls: i64,
    claim: crate::page::alloc::ClaimStats,
    /// The engine's refusal text when assembly passed its limit: which one (output or scratch).
    over_cap: String,
    /// Each locked check: its site, the manifest's size, the need (with FIXED_BYTES) and its
    /// refusal ('' passed), reserved at `arm` so a check under the metapage allocates nothing.
    locked: std::cell::RefCell<Vec<(&'static str, u64, Option<u64>, &'static str)>>,
}

/// Test builds: this backend's last inserter attempt (`test_last_merge`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Clone, Debug, Default)]
pub(crate) struct Record {
    pub(crate) outcome: &'static str,
    pub(crate) chain_ids_taken: i64,
    pub(crate) claimed_pages: String,
    pub(crate) holds: i64,
    pub(crate) extended: i64,
    pub(crate) budget: i64,
    pub(crate) estimate: Option<i64>,
    pub(crate) heap_peak: i64,
    pub(crate) inputs: String,
    pub(crate) reached: &'static str,
    pub(crate) stopped_at: &'static str,
    pub(crate) limit: &'static str,
    pub(crate) walked_pages: i64,
    pub(crate) free_scans: i64,
    pub(crate) max_hold_extended: i64,
    pub(crate) probes: i64,
    pub(crate) maps: i64,
    pub(crate) prepares: i64,
    pub(crate) examined_bytes: i64,
    pub(crate) probed: String,
    pub(crate) checksummed: String,
    pub(crate) prepared: String,
    pub(crate) planned_generation: i64,
    pub(crate) output_bytes: i64,
    pub(crate) manifest_bytes: i64,
    pub(crate) next_chain_id: i64,
    pub(crate) engine: Option<i64>,
    pub(crate) bound: Option<i64>,
    pub(crate) am: Option<i64>,
    pub(crate) need: Option<i64>,
    pub(crate) refusal: &'static str,
    pub(crate) limit_charge: i64,
    pub(crate) locked: String,
    /// R14's AM classes A1 to A6 in the attempt: the charge of each at planning's manifest size
    /// (None if no run was admitted) and the most heap its sites held above their levels.
    pub(crate) site_charges: [Option<i64>; 6],
    pub(crate) site_peaks: [i64; 6],
    /// Not a column of `test_last_merge` (it has its 32): what the engine said when assembly
    /// passed its limit, which names the limit that fired ("output" or "scratch"), else ''.
    /// Only the pg tests read it.
    #[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
    pub(crate) over_cap: String,
    /// Not columns either: the bytes planning's pruning freed and how many times `plan` said so
    /// (once an attempt that got as far as pruning, else 0), for the pg tests of RC-I11.
    #[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
    pub(crate) pruned: i64,
    #[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
    pub(crate) pruned_calls: i64,
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
thread_local! {
    static LAST: std::cell::RefCell<Record> = std::cell::RefCell::new(Record::default());
}

/// Test builds: this backend's last attempt's record.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn last() -> Record {
    LAST.with(|l| l.borrow().clone())
}

/// The attempt's heap scope: none until planning opens it, so an attempt that ended before (or a
/// test's, which opens its own) reports none.
enum Scope {
    Unopened,
    #[cfg(feature = "measure")]
    Open { _scope: crate::measure::AttemptScope },
    #[cfg(not(feature = "measure"))]
    Open,
}

impl Scope {
    /// Planning's pruning freed `freed` bytes of what was live before the attempt (RC-I11).
    fn pruned(&mut self, _freed: usize) {
        #[cfg(feature = "measure")]
        if let Scope::Open { _scope } = self {
            _scope.pruned(_freed);
        }
    }
}

impl Attempt {
    pub(crate) fn arm(index: &PgRelation) -> Attempt {
        #[cfg(not(feature = "measure"))]
        let _ = index;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::reset_ops();
        #[cfg(feature = "measure")]
        {
            crate::scratch_server::scratch_server_attach();
            crate::measure::gap_start();
            crate::measure::sites_attempt(true);
        }
        Attempt {
            outcome: None,
            committed: None,
            outstanding: Cell::new(false),
            took: Cell::new(None),
            extended: Cell::new(0),
            stats: PlanStats::default(),
            plan_us: 0,
            publish_wait_us: 0,
            scope: Scope::Unopened,
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            claimed: crate::page::alloc::Runs::default(),
            #[cfg(feature = "measure")]
            _who: crate::measure::Claimant::Merge.enter(),
            #[cfg(feature = "measure")]
            index: index.oid().to_u32(),
            #[cfg(feature = "measure")]
            planned: (0, 0),
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            rec: Rec { locked: std::cell::RefCell::new(Vec::with_capacity(4)), ..Rec::default() },
        }
    }

    /// Test builds: a locked admission check at `site` over a manifest of `bytes`, and its result.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    fn locked(&self, site: &'static str, bytes: u64, r: &Result<u64, crate::merge::Refused>) {
        use crate::merge::{Refused, FIXED_BYTES};
        let (need, refusal) = match *r {
            Ok(n) => (Some(n), ""),
            Err(Refused::OverBudget { need }) => (need, "over-budget"),
            Err(Refused::ManifestTooLarge { .. }) => (None, "manifest-too-large"),
        };
        let mut l = self.rec.locked.borrow_mut();
        if l.len() < l.capacity() {
            l.push((site, bytes, need.and_then(|n| n.checked_add(FIXED_BYTES)), refusal));
        }
    }

    /// Opens the attempt's heap scope (step 6), once.
    pub(crate) fn open_scope(&mut self) {
        assert!(matches!(self.scope, Scope::Unopened), "the attempt's scope opens once");
        #[cfg(feature = "measure")]
        {
            self.scope = Scope::Open { _scope: crate::measure::AttemptScope::open() };
        }
        #[cfg(not(feature = "measure"))]
        {
            self.scope = Scope::Open;
        }
    }

    /// A claim's progress, as each hold completes and each extension outside a hold happens
    /// (finding 3): the chain id a hold took, whether it recorded pages, the blocks extended.
    /// Cells only: it can't raise.
    fn progress(&self, p: Progress) {
        match p {
            Progress::Hold { chain_id, pages, extended } => {
                if chain_id.is_some() {
                    self.took.set(chain_id);
                }
                if pages > 0 {
                    self.outstanding.set(true);
                }
                self.extended.set(self.extended.get() + u64::from(extended));
            }
            Progress::Extended(n) => self.extended.set(self.extended.get() + u64::from(n)),
        }
    }

    /// The pages a claim returned and its statistics (test builds keep them for
    /// `merge_run_taken` and the record).
    fn claimed(&mut self, _c: &Claim, _stats: crate::page::alloc::ClaimStats) {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            self.claimed = self.claimed.union(&_c.pages);
            self.rec.claim = _stats;
        }
    }

    /// The swap published as `o` (merged, or refused with its claims published unused): counted
    /// now, in `on_commit`, which allocates nothing and can't raise (I13).
    fn commit(&mut self, o: Outcome) {
        let mut c = COUNTERS.get();
        c.attempts += 1;
        *c.outcome(o) += 1;
        COUNTERS.set(c);
        self.committed = Some(o);
        self.outstanding.set(false);
    }

    /// The attempt ended as `o`; dropping it counts.
    pub(crate) fn end(mut self, o: Outcome) {
        self.outcome = Some(o);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut c = COUNTERS.get();
        let outcome = self.committed.unwrap_or(self.outcome.unwrap_or(Outcome::Errored));
        if self.committed.is_none() {
            c.attempts += 1;
            *c.outcome(outcome) += 1;
        }
        let p = &self.stats;
        c.left_over_cap += p.left_for(Reason::OverCap);
        c.left_excluded += p.left_for(Reason::Excluded);
        c.left_barrier += p.left_for(Reason::Barrier);
        c.left_under_target += p.left_for(Reason::UnderTarget);
        c.left_singleton += p.left_for(Reason::Singleton);
        c.left_not_cached += p.left_for(Reason::NotCached);
        c.left_damaged += p.left_for(Reason::Damaged);
        c.left_over_budget += p.left_for(Reason::OverBudget);
        c.probes += p.probes;
        c.maps += p.maps;
        c.prepares += p.prepares;
        c.examined_bytes += p.examined;
        c.plan_us = c.plan_us.saturating_add(self.plan_us);
        c.publish_wait_us = c.publish_wait_us.saturating_add(self.publish_wait_us);
        c.extended_blocks += self.extended.get();
        c.release_deferred += u64::from(self.outstanding.get());
        COUNTERS.set(c);
        #[cfg(feature = "measure")]
        {
            crate::measure::attempt_end(self.index, outcome.name());
            crate::measure::gap_stop();
        }
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        LAST.with(|l| *l.borrow_mut() = self.record(outcome));
        // the sites are read by the record, then closed
        #[cfg(feature = "measure")]
        crate::measure::sites_attempt(false);
    }
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
impl Attempt {
    /// The record of the attempt as it ends as `outcome`, from what it captured and holds.
    fn record(&self, outcome: Outcome) -> Record {
        let ids = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let i = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let (r, p) = (&self.rec, &self.stats.record);
        let a = r.admitted.as_ref();
        let am = a.and_then(|a| a.am(r.manifest_bytes));
        let engine = a.map(|a| a.engine());
        let estimate = engine.zip(am).and_then(|((e, _), am)| e.checked_add(am));
        let need = match a {
            Some(_) => estimate.and_then(|e| e.checked_add(crate::merge::FIXED_BYTES)),
            None => p.need,
        };
        Record {
            outcome: outcome.name(),
            chain_ids_taken: i64::from(self.took.get().is_some()),
            claimed_pages: self.claimed.pages().map(|b| b.to_string()).collect::<Vec<_>>().join(","),
            holds: i64::from(r.claim.holds),
            extended: i64::from(r.claim.extended()),
            budget: i(a.map_or(r.budget, |a| a.budget())),
            estimate: estimate.map(i),
            heap_peak: match &self.scope {
                #[cfg(feature = "measure")]
                Scope::Open { _scope } => _scope.peak() as i64,
                _ => 0,
            },
            inputs: a.map_or_else(String::new, |a| ids(&a.inputs().iter().map(|m| m.chain_id).collect::<Vec<_>>())),
            reached: crate::mutations::reached(),
            stopped_at: crate::mutations::stopped_at(),
            limit: match p.limit {
                None => "",
                Some(crate::merge::Limit::Probes) => "probes",
                Some(crate::merge::Limit::Maps) => "maps",
                Some(crate::merge::Limit::Prepares) => "prepares",
                Some(crate::merge::Limit::Examined) => "examined",
            },
            walked_pages: i(p.walked_pages),
            free_scans: i64::from(r.claim.free_scans),
            max_hold_extended: i64::from(r.claim.max_hold_extended),
            probes: i(self.stats.probes),
            maps: i(self.stats.maps),
            prepares: i(self.stats.prepares),
            examined_bytes: i(self.stats.examined),
            probed: ids(&p.probed),
            checksummed: ids(&p.checksummed),
            prepared: p.prepared.iter().map(|run| format!("{{{}}}", ids(run))).collect::<Vec<_>>().join(","),
            planned_generation: i(r.generation),
            output_bytes: i(r.output_bytes),
            manifest_bytes: i(r.manifest_bytes),
            next_chain_id: i(r.next_chain_id),
            engine: engine.map(|e| i(e.0)),
            bound: engine.map(|e| i(e.1)),
            am: am.map(i),
            need: need.map(i),
            refusal: p.refusal,
            limit_charge: i(p.limit_charge),
            locked: r.locked.borrow().iter().map(|(site, bytes, need, refusal)| format!("{site}:{bytes}:{}:{refusal}", need.map_or_else(|| "null".into(), |n| n.to_string()))).collect::<Vec<_>>().join(";"),
            over_cap: r.over_cap.clone(),
            pruned: r.pruned,
            pruned_calls: r.pruned_calls,
            site_charges: {
                #[cfg(feature = "measure")]
                let terms = a.and_then(|a| a.terms(r.manifest_bytes));
                #[cfg(not(feature = "measure"))]
                let terms: Option<[(&str, u64); 6]> = None;
                std::array::from_fn(|k| terms.map(|t| i(t[k].1)))
            },
            site_peaks: {
                #[cfg(feature = "measure")]
                let peaks = crate::measure::site_peaks();
                #[cfg(not(feature = "measure"))]
                let peaks = [0usize; 6];
                std::array::from_fn(|k| i64::try_from(peaks[k]).unwrap_or(i64::MAX))
            },
        }
    }
}
// ---- the merge, through R7's states ----

/// Publication's polls of the structure lock before it gives up (`publish_busy`): 16 sleeps
/// (1, 2, 4, 8, then 10 ms each: about 135 ms), and no 17th. A flush past four times its threshold
/// and a new jsonb path keep polling until cancelled; a merge can wait for a later statement.
pub(crate) const INSERT_PUBLISH_POLLS: u32 = 16;

fn publish_polls() -> u32 {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(n) = crate::mutations::publish_polls() {
        return n;
    }
    INSERT_PUBLISH_POLLS
}

/// What the output's manifest entry needs from its assembly.
struct OutputEntry {
    rows: u64,
    format_version: u32,
}

/// Claimed and copying: the chain writer over the claim's pages, the cache file's draft, and the
/// assembled output they copy.
pub(crate) struct Writing<'a> {
    rel: &'a PgRelation,
    writer: ChainWriter<'a>,
    draft: Draft,
    claims: Vec<Claim>,
    assembled: bitbm25::Assembled,
    entry: OutputEntry,
}

/// Written: the chain, its bytes' CRC, the claims, the ready draft, and the WAL of the chain id
/// flushed, all before the structure lock.
pub(crate) struct Finished<'a> {
    rel: &'a PgRelation,
    chain: ChainRef,
    crc: u32,
    claims: Vec<Claim>,
    draft: Draft,
    entry: OutputEntry,
    wal: WalFlushed,
}

/// Leaving the merge: the claims to give back, the draft (its temporary file goes when it drops),
/// and what the attempt ends as, decided where it stopped: a pending interrupt is `Interrupted`
/// whichever check saw it, publication's poll bound `PublishBusy`, a full metapage or a locked
/// admission check `DeferredPlanning`.
pub(crate) struct Cancelling {
    claims: Vec<Claim>,
    _draft: Option<Draft>,
    outcome: Outcome,
}

impl Cancelling {
    /// Gives the claims back (`alloc::release`) in normal control flow, never in a Drop; a
    /// release the metapage has no room for leaves them to `ReclaimInFlight` after the transaction
    /// ends (`release_deferred`).
    pub(crate) fn release(self, rel: &PgRelation, attempt: &Attempt) -> Outcome {
        if crate::page::alloc::release(rel, &self.claims) == Released::Released {
            attempt.outstanding.set(false);
        }
        self.outcome
    }
}

/// How a copy's failure ends: the engine's stop (`Assembled::copy_to` asks it before each read) or
/// the AM writer's cancel is `Interrupted`; any other error is raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyFailure {
    Interrupted,
    Raise,
}

pub(crate) fn copy_failure(e: &std::io::Error) -> CopyFailure {
    match e.kind() {
        std::io::ErrorKind::Interrupted => CopyFailure::Interrupted,
        _ if e.get_ref().is_some_and(|i| i.is::<Cancelled>()) => CopyFailure::Interrupted,
        _ => CopyFailure::Raise,
    }
}

/// The AM writer's stop (`bitbm25.test_cancel_after_bytes`).
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the merge's copy was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The pages a chain of `len` bytes takes: one per `CAPACITY` bytes, at least one.
pub(crate) fn claim_pages(len: u64) -> u32 {
    len.div_ceil(crate::page::CAPACITY as u64).max(1) as u32
}

/// The claim of the assembled output's exact page count (`try_claim`): the stop, the admission
/// asked with the manifest's encoded size in the first hold, the merge's points, the attempt's
/// progress recorder, and the chain id taken in the first admitted hold. An early end is
/// `Cancelling` with what earlier holds recorded.
pub(crate) fn begin_writing<'a>(rel: &'a PgRelation, assembled: bitbm25::Assembled, admission: &Admission, attempt: &mut Attempt) -> Result<Writing<'a>, Cancelling> {
    let n = claim_pages(assembled.len());
    let admit = |bytes: u64| {
        let checked = admission.check(bytes);
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        attempt.locked("claim", bytes, &checked);
        checked.is_ok()
    };
    let progress = |p: Progress| attempt.progress(p);
    let r = try_claim(rel, n, &HeldInterrupts::pending, &admit, Points::Merge, &progress, TakeId::InFirstAdmittedHold);
    let info = assembled.info().clone();
    let entry = OutputEntry { rows: info.rows, format_version: info.format_version };
    #[cfg(feature = "measure")]
    match &r {
        Ok(c) => crate::measure::claim_phase(rel, crate::measure::ClaimEnd::Pages(&c.claim.pages), &c.stats, c.lsn),
        Err(u) => {
            let end = match u.why {
                NoClaim::Full => crate::measure::ClaimEnd::Full,
                NoClaim::Grown { manifest_bytes } => crate::measure::ClaimEnd::Grown(manifest_bytes),
                NoClaim::Stopped => crate::measure::ClaimEnd::Stopped,
            };
            crate::measure::claim_phase(rel, end, &u.stats, u.lsn);
        }
    }
    match r {
        Ok(c) => {
            attempt.claimed(&c.claim, c.stats);
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::reach("claimed");
            let chain_id = c.chain_id.expect("the first admitted hold takes the chain id");
            // A5: the output's page list and the claim kept for the swap (the writer's own page
            // buffer is fixed, A7)
            let (pages, claims) = {
                let _site = am_site!(A5);
                (c.claim.pages.pages().collect::<Vec<_>>(), vec![c.claim])
            };
            let writer = ChainWriter::with_pages(rel, Kind::Segment, chain_id, pages);
            let w = Writing { rel, writer, draft: Draft::stream_unrepaired(rel), claims, assembled, entry };
            crate::inject::injection_point(c"bitbm25-insert-merge-after-claim");
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::error_at("after-claim");
            Ok(w)
        }
        Err(u) => {
            attempt.claimed(&u.claim, u.stats);
            // the chain id a hold took, reported on every exit (I5), as the recorder heard it
            debug_assert!(u.chain_id.is_none() || u.chain_id == attempt.took.get());
            let outcome = match u.why {
                NoClaim::Stopped => Outcome::Interrupted,
                NoClaim::Full | NoClaim::Grown { .. } => Outcome::DeferredPlanning,
            };
            Err(Cancelling { claims: vec![u.claim], _draft: None, outcome })
        }
    }
}

impl<'a> Writing<'a> {
    /// The output copied into the chain and the draft, 1 MiB at a time, the stop asked before each.
    pub(crate) fn copy(mut self) -> Result<Writing<'a>, Cancelling> {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::at("copy");
        let r = {
            let mut out = Teed(CancelAfter::new(&mut self.writer), &mut self.draft);
            let r = self.assembled.copy_to(&mut out, &HeldInterrupts::pending);
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            if r.is_ok() {
                out.0.copy_point(true);
            }
            r
        };
        match r {
            Ok(()) => {
                #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                crate::mutations::reach("copied");
                Ok(self)
            }
            Err(e) => match copy_failure(&e) {
                CopyFailure::Interrupted => Err(self.cancel(Outcome::Interrupted)),
                CopyFailure::Raise => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
            },
        }
    }

    /// The chain's last page, the draft synced, and the WAL of the chain id flushed, all before the
    /// structure lock; then the point `bitbm25-insert-merge-finished` and an explicit check.
    pub(crate) fn finish(self) -> Result<Finished<'a>, Cancelling> {
        let Writing { rel, writer, draft, claims, assembled, entry } = self;
        let (chain, crc, _) = writer.finish().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        drop(assembled);
        let draft = draft.finish(rel);
        let wal = crate::cache::flush_wal(rel);
        crate::inject::injection_point(c"bitbm25-insert-merge-finished");
        let f = Finished { rel, chain, crc, claims, draft, entry, wal };
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            crate::mutations::reach("finished");
            crate::mutations::error_at("finish");
            crate::mutations::at("finished");
        }
        if HeldInterrupts::pending() || cancel_at(-2) {
            return Err(f.cancel(Outcome::Interrupted));
        }
        Ok(f)
    }

    pub(crate) fn cancel(self, outcome: Outcome) -> Cancelling {
        Cancelling { claims: self.claims, _draft: Some(self.draft), outcome }
    }
}

impl Finished<'_> {
    /// Installs the cache file and swaps (R8), under the caller's structure lock:
    /// - the file installed (`cache::install`), its directory sync taken, then the last check for
    ///   a cancel (pending: the file removed, no swap, `Interrupted`);
    /// - `swap_then`, whose `on_commit` counts the attempt (`commit`): published, the file stays
    ///   (`disarm`) and its directory is synced by the caller after the lock; refused (an input or
    ///   its exclusion changed), the swap published the claims unused and advanced the generation,
    ///   and the file is removed here, still under the lock;
    /// - an ERROR before `on_commit` removes the file as it unwinds; after it, a publication's is
    ///   disarmed and a refusal's removed.
    pub(crate) fn publish(self, guard: &StructureGuard<'_>, attempt: &mut Attempt, delta: impl FnOnce(SegmentEntry, Vec<Claim>) -> Delta) -> Result<(Swapped, DirSync), Cancelling> {
        let Finished { rel, chain, crc, claims, draft, entry, wal } = self;
        let pages = crate::page::alloc::written(&claims);
        let seg = SegmentEntry { chain, rows: entry.rows, format_version: entry.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages };
        let mut installed = Some(crate::cache::install(guard, &wal, [(&seg, draft)]));
        crate::inject::injection_point(c"bitbm25-insert-merge-installed");
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            crate::mutations::reach("installed");
            crate::mutations::error_at("installed");
            crate::mutations::at("publish-last");
        }
        if HeldInterrupts::pending() || cancel_at(-1) {
            drop(installed);
            return Err(Cancelling { claims, _draft: None, outcome: Outcome::Interrupted });
        }
        let dirs = installed.as_ref().map_or_else(DirSync::none, Installed::sync_list);
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        let merge_swap = crate::mutations::MergeSwap::enter();
        let swapped = crate::page::manifest::swap_then(rel, delta(seg, claims), |s| {
            if s.refused {
                attempt.commit(Outcome::Refused);
            } else {
                attempt.commit(Outcome::Merged);
                if let Some(i) = installed.take() {
                    i.disarm();
                }
            }
        });
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            drop(merge_swap);
            crate::mutations::reach("swapped");
        }
        // a refusal's file goes here, under the structure lock still
        drop(installed);
        if swapped.refused {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::error_at("refusal");
            return Ok((swapped, DirSync::none()));
        }
        Ok((swapped, dirs))
    }

    pub(crate) fn cancel(self, outcome: Outcome) -> Cancelling {
        Cancelling { claims: self.claims, _draft: Some(self.draft), outcome }
    }
}

/// The AM writer's stop in test builds (`bitbm25.test_cancel_after_bytes`: past that many bytes the
/// copy is cancelled); in other builds the writer itself.
struct CancelAfter<'w, W: std::io::Write> {
    inner: &'w mut W,
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    written: u64,
    /// Whether the point `bitbm25-insert-merge-copy` has run in this copy.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pointed: bool,
}

/// The bytes the copy has written when the point `bitbm25-insert-merge-copy` runs (R7: after 64 kB).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
const COPY_POINT_BYTES: u64 = 64 * 1024;

impl<'w, W: std::io::Write> CancelAfter<'w, W> {
    fn new(inner: &'w mut W) -> Self {
        CancelAfter {
            inner,
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            written: 0,
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            pointed: false,
        }
    }

    /// The point `bitbm25-insert-merge-copy`, once per copy: after the write that took it past
    /// 64 kB, or, for an output of less, when the copy ends (so a test can park every copy).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    fn copy_point(&mut self, ended: bool) {
        if !self.pointed && (ended || self.written >= COPY_POINT_BYTES) {
            self.pointed = true;
            crate::inject::injection_point(c"bitbm25-insert-merge-copy");
        }
    }
}

impl<W: std::io::Write> std::io::Write for CancelAfter<'_, W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            let limit = crate::mutations::cancel_after_bytes();
            if limit > 0 && self.written >= limit as u64 {
                crate::mutations::saw_stop();
                return Err(std::io::Error::other(Cancelled));
            }
            self.written += b.len() as u64;
        }
        let n = self.inner.write(b)?;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        self.copy_point(false);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Test builds: whether `bitbm25.test_cancel_after_bytes` asks for a stop at the check it names
/// (-1: publication's last check; -2: the check after `finish`).
fn cancel_at(_which: i32) -> bool {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::cancel_after_bytes() == _which {
        crate::mutations::mark("bitbm25-mutation:test_cancel_after_bytes");
        crate::mutations::saw_stop();
        return true;
    }
    false
}

/// The inserter's merge of the admitted run (§4.3, R7, R8): assembled under the cap, claimed,
/// copied, finished, then published under the structure lock if publication gets it within its
/// polls and the admission still holds at the manifest's size. Every early end gives its claims
/// back and is the attempt's outcome. It owns `prepared`, whose scratch directory goes once the
/// copy has finished.
pub(crate) fn merge_run(index: &PgRelation, prepared: Prepared, admission: &Admission, _held: &HeldInterrupts, _guard: &MergeGuard<'_>, attempt: &mut Attempt) -> Outcome {
    let Prepared { merge: p, scratch } = prepared;
    let cap = admission.cap();
    #[cfg(feature = "measure")]
    crate::measure::selected(index, &p, admission, attempt.planned.0, attempt.planned.1);
    // before the first stop of assembly, after the trace's `phase=selected` line (R7)
    crate::inject::injection_point(c"bitbm25-insert-merge-assembly");
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("assemble");
    let assembled = {
        // test builds: the twin oracles' negative control relabels one row while this assembles
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        let _relabel = crate::mutations::relabel();
        match p.output_limit(cap).scratch_limit(crate::merge::scratch_limit(cap)).assemble() {
            Ok(a) => a,
            Err(e) => match assemble_failure(&e) {
                AssembleFailure::OverCap => {
                    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                    {
                        attempt.rec.over_cap = e.to_string();
                    }
                    return Outcome::OutputOverCap;
                }
                AssembleFailure::Interrupted => return Outcome::Interrupted,
                AssembleFailure::Raise => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
            },
        }
    };
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        crate::mutations::reach("assembled");
        attempt.rec.output_bytes = assembled.len();
    }
    crate::inject::injection_point(c"bitbm25-insert-merge-before-claim-lock");
    let finished = begin_writing(index, assembled, admission, attempt).and_then(Writing::copy).and_then(Writing::finish);
    drop(scratch);
    let finished = match finished {
        Ok(f) => f,
        Err(c) => return c.release(index, attempt),
    };
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = crate::merge::BEFORE_SWAP.with(|h| h.take()) {
        f(index);
    }
    let (abandoned, polls, limit) = (Cell::new(None), Cell::new(0u32), publish_polls());
    let abandon = || {
        if HeldInterrupts::pending() {
            abandoned.set(Some(Outcome::Interrupted));
            return true;
        }
        polls.set(polls.get() + 1);
        if polls.get() >= limit {
            abandoned.set(Some(Outcome::PublishBusy));
            return true;
        }
        false
    };
    // after the claims and the copy, before anything asks for the structure lock (R7)
    crate::inject::injection_point(c"bitbm25-insert-merge-before-lock");
    // measure builds: the publication gate (I16), just before the structure lock is asked for
    #[cfg(feature = "measure")]
    if !crate::measure::publication_gate(&HeldInterrupts::pending) {
        return finished.cancel(Outcome::Interrupted).release(index, attempt);
    }
    let started = std::time::Instant::now();
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("publish-poll");
    let guard = crate::page::manifest::structure_lock_polling(index, Waiter::Publication, Some(&abandon));
    attempt.publish_wait_us += micros(started);
    let Some(guard) = guard else {
        let why = abandoned.get().expect("abandon says why it gave up");
        return finished.cancel(why).release(index, attempt);
    };
    // the swap's admission, at the manifest's size while the lock holds it (R14)
    let bytes = crate::page::meta::read_meta(index).manifest.bytes;
    let checked = admission.check(bytes);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    attempt.locked("swap", bytes, &checked);
    if checked.is_err() {
        #[cfg(feature = "measure")]
        crate::measure::grown_at_swap(index, admission, bytes);
        drop(guard);
        return finished.cancel(Outcome::DeferredPlanning).release(index, attempt);
    }
    let inputs = admission.inputs().to_vec();
    let output = finished.chain.chain_id;
    let published = finished.publish(&guard, attempt, |output, claims| Delta::ReplaceSegments { inputs: inputs.clone(), output: Some(output), claims });
    drop(guard);
    match published {
        Ok((swapped, dirs)) => {
            dirs.sync();
            if swapped.refused {
                // as VACUUM's merge logs its refusal (R8): an input or its exclusion changed under the merge
                pgrx::log!("{}", crate::vacuum::refused_line(&index.name(), Some(output)));
                return Outcome::Refused;
            }
            // the inputs' mappings serve no manifest now (R19)
            let incarnation = crate::page::meta::read_meta(index).incarnation;
            for i in &inputs {
                crate::view::drop_slot(index, incarnation, i.chain_id);
            }
            Outcome::Merged
        }
        Err(c) => c.release(index, attempt),
    }
}

/// Test builds: Task 9's callers keep `(Outcome, Taken)`. Arms an attempt (no scope of its own:
/// the caller's stays the only one, I1) and holds interrupts off, as `aminsertcleanup` does, then
/// `merge_run`; `Taken` is what the attempt's claim took.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn merge_run_taken(index: &PgRelation, prepared: Prepared, admission: &Admission, guard: &MergeGuard<'_>) -> (Outcome, crate::merge::Taken) {
    let mut attempt = Attempt::arm(index);
    let held = HeldInterrupts::enter();
    let o = merge_run(index, prepared, admission, &held, guard, &mut attempt);
    let taken = crate::merge::Taken { chain_ids: u64::from(attempt.took.get().is_some()), pages: attempt.claimed.clone() };
    attempt.end(o);
    drop(held);
    (o, taken)
}
