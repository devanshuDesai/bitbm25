//! Merges (write-path spec §4.3; R6, R8, R14): the merge lock, the runs VACUUM and the inserter
//! may merge (`candidates`), R14's admission, the backend's memory of refused runs
//! (`Rejections`), and the prepared path's `merge_run`, which only the tests drive until Task 10
//! wires the inserter: VACUUM keeps W0's unprepared merge (P6).

// Until Task 10 wires the inserter, only the tests reach its path (planning, `merge_run`).
#![cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::descriptor::Descriptor;
use crate::page::manifest::{MergeInput, SegmentEntry, HELD};
use crate::page::CAPACITY;

// ---- the merge lock (R6) ----

/// The merge lock: a heavyweight lock on the index's page `InvalidBlockNumber`, held by whoever
/// merges or bulk-deletes, so a merge's inputs and their exclusions change only under it.
pub(crate) struct MergeGuard<'a> {
    rel: &'a PgRelation,
    held: bool,
}

impl<'a> MergeGuard<'a> {
    /// Test builds: a guard over no lock, for `bitbm25.test_skip_merge_lock`'s races (I15).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pub(crate) fn bypassed(rel: &'a PgRelation) -> MergeGuard<'a> {
        MergeGuard { rel, held: false }
    }
}

/// Microseconds this backend waited for the merge lock, over the blocking takes.
pub(crate) static MERGE_LOCK_WAIT_US: AtomicU64 = AtomicU64::new(0);

/// Takes the merge lock (`wait`: blocking, timed; else None when busy). Lock order: the merge
/// lock, then the structure lock, then buffers; taking it while this backend holds a structure
/// lock is a bug, refused as `internal` before anything waits.
pub(crate) fn merge_lock(index: &PgRelation, wait: bool) -> Option<MergeGuard<'_>> {
    if HELD.load(Relaxed) != 0 {
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "bitbm25: the merge lock was asked for while the structure lock is held")
            .detail("Lock order: the merge lock, then the structure lock.")
            .hint("This is a bug in pg_bitbm25; please report it with the statement.")
            .raise();
    }
    const MODE: pg_sys::LOCKMODE = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;
    // SAFETY: a heavyweight page lock on an open relation, released by the guard (or at abort).
    unsafe {
        if wait {
            let t = std::time::Instant::now();
            pg_sys::LockPage(index.as_ptr(), pg_sys::InvalidBlockNumber, MODE);
            MERGE_LOCK_WAIT_US.fetch_add(t.elapsed().as_micros() as u64, Relaxed);
        } else if !pg_sys::ConditionalLockPage(index.as_ptr(), pg_sys::InvalidBlockNumber, MODE) {
            return None;
        }
    }
    Some(MergeGuard { rel: index, held: true })
}

impl Drop for MergeGuard<'_> {
    fn drop(&mut self) {
        if self.held {
            // SAFETY: held since `merge_lock`.
            unsafe { pg_sys::UnlockPage(self.rel.as_ptr(), pg_sys::InvalidBlockNumber, pg_sys::ExclusiveLock as pg_sys::LOCKMODE) }
        }
    }
}

// ---- candidates ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Who {
    Vacuum,
    Inserter,
}

/// Why a run is left (the inserter keeps each rejected run with its reason).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Reason {
    /// A member over the cap, alone after the split.
    OverCap,
    /// A member has an exclusion (the inserter reads none), or the plan rewrites one segment.
    Excluded,
    /// An entry whose bounds were not read (a remembered miss, or not mapped): no run crosses it.
    Barrier,
    /// Trimming to `target_segment_count` leaves fewer than two members.
    UnderTarget,
    /// A run of one segment, after any cap split or target trimming (I12).
    Singleton,
    /// An input with no cache file mapped (the inserter never builds one).
    NotCached,
    /// An input whose cache file's bytes are not its segment's.
    Damaged,
    /// R14: estimate + FIXED_BYTES over the budget.
    OverBudget,
}

/// A run the plan names: its merge group, its members (manifest positions, oldest first), the
/// newest member's position, their bytes and live rows, and why it is left (None: a candidate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) group: usize,
    pub(crate) members: Vec<usize>,
    pub(crate) newest: usize,
    pub(crate) bytes: u64,
    pub(crate) live: u64,
    pub(crate) rejected: Option<Reason>,
}

/// The merge groups (R19): per group its members in manifest order, and the entries that split
/// them (bounds not read).
#[derive(Clone, Debug, Default)]
pub(crate) struct Groups {
    pub(crate) members: Vec<Vec<usize>>,
    pub(crate) barriers: Vec<usize>,
}

impl Groups {
    /// One group of every entry.
    pub(crate) fn all(n: usize) -> Groups {
        Groups { members: vec![(0..n).collect()], barriers: Vec::new() }
    }
}

/// W0's target trimming (vacuum.rs before Task 9): a run of two or more with a live row, whose
/// merge would leave fewer than `target` of `count` segments, merges only its newest
/// `count + 1 − target` members (saturating); fewer than two is `UnderTarget`.
pub(crate) fn trim(members: &[usize], live: u64, count: usize, target: usize) -> Result<&[usize], Reason> {
    if members.len() >= 2 && live > 0 && (count + 1).saturating_sub(members.len()) < target {
        let keep = (count + 1).saturating_sub(target);
        if keep < 2 {
            return Err(Reason::UnderTarget);
        }
        return Ok(&members[members.len() - keep..]);
    }
    Ok(members)
}

/// The runs to merge, shared by VACUUM and the inserter: per group the engine's `merge_plan`,
/// a group of several split by the cap (R27). For `Who::Vacuum`: the runs VACUUM's loop acts on,
/// in W0's order (the last run of the last plan group of the last merge group first), untrimmed:
/// VACUUM trims each with its own dynamic count. For `Who::Inserter`: every run, rejected ones kept with their
/// reason, trimmed at the manifest's count, ordered by their newest member, newest first (I4).
pub(crate) fn candidates(entries: &[SegmentEntry], groups: &Groups, cap: Option<u64>, threshold: f64, target: usize, who: Who) -> Vec<Run> {
    let live_of = |m: &[usize]| -> u64 { m.iter().map(|&i| entries[i].rows - entries[i].excluded).sum() };
    let run = |group: usize, members: Vec<usize>, rejected: Option<Reason>| Run {
        group,
        newest: *members.last().expect("a run has a member"),
        bytes: members.iter().map(|&i| entries[i].chain.bytes).sum(),
        live: live_of(&members),
        members,
        rejected,
    };
    let barrier: HashSet<usize> = groups.barriers.iter().copied().collect();
    let mut out = Vec::new();
    for (g, members) in groups.members.iter().enumerate() {
        // the members between barriers (VACUUM has none: it builds every file it needs)
        let mut stretches: Vec<Vec<usize>> = vec![Vec::new()];
        for &i in members {
            if barrier.contains(&i) {
                if who == Who::Inserter {
                    out.push(run(g, vec![i], Some(Reason::Barrier)));
                }
                stretches.push(Vec::new());
            } else {
                stretches.last_mut().expect("one at least").push(i);
            }
        }
        for stretch in stretches.into_iter().filter(|s| !s.is_empty()) {
            let stats: Vec<_> = stretch.iter().map(|&i| entries[i].stats()).collect();
            let plan: Vec<Vec<usize>> = bitbm25::merge_plan(&stats, threshold).into_iter().map(|p| p.into_iter().map(|j| stretch[j]).collect()).collect();
            let mut runs = Vec::new();
            for group in &plan {
                if group.len() == 1 {
                    // a rewrite: it only drops excluded rows
                    runs.push((group.clone(), (who == Who::Inserter).then_some(Reason::Excluded)));
                    continue;
                }
                let bytes: Vec<u64> = group.iter().map(|&i| entries[i].chain.bytes).collect();
                for r in crate::build::split_by_cap(&bytes, cap) {
                    let m = group[r].to_vec();
                    let rejected = match (m.len(), cap) {
                        (1, Some(c)) if entries[m[0]].chain.bytes > c => Some(Reason::OverCap),
                        (1, _) => Some(Reason::Singleton),
                        _ => None,
                    };
                    runs.push((m, rejected));
                }
            }
            for (m, rejected) in runs {
                match who {
                    Who::Vacuum if rejected.is_none() => out.push(run(g, m, None)),
                    Who::Vacuum => {}
                    Who::Inserter => {
                        let rejected = rejected.or_else(|| m.iter().any(|&i| entries[i].exclusion.is_some()).then_some(Reason::Excluded));
                        let (m, rejected) = match rejected {
                            Some(r) => (m, Some(r)),
                            None => match trim(&m, live_of(&m), entries.len(), target) {
                                Ok(t) => (t.to_vec(), None),
                                Err(r) => (m, Some(r)),
                            },
                        };
                        out.push(run(g, m, rejected));
                    }
                }
            }
        }
    }
    match who {
        // W0's order: the plans of every group in turn, walked from the last run back
        Who::Vacuum => out.reverse(),
        Who::Inserter => out.sort_by_key(|r| std::cmp::Reverse(r.newest)),
    }
    out
}

// ---- admission (R14) ----

/// R14 class A7: GenericXLog's state, the draft's writer and pages, the copy buffer, the extend
/// slots, the held region's state, the stop closures, the metapage copies, allocator overhead and
/// the engine's small structs (`bitbm25::MERGE_FIXED`, 1 MiB of it); itemized in Task 10.
pub(crate) const FIXED_BYTES: u64 = 4 << 20;
/// Map probes per attempt, misses included (I20).
pub(crate) const INSERT_PROBE_LIMIT: usize = 256;
/// New mappings per attempt.
pub(crate) const INSERT_MAP_LIMIT: usize = 64;
/// `Merge::prepare` calls per attempt.
pub(crate) const INSERT_PREPARE_LIMIT: usize = 4;
/// A larger encoded manifest, at planning or at the swap's admission, defers the inserter's
/// merge whatever the budget (R14, I37).
pub(crate) const INSERT_MANIFEST_BYTES: u64 = 4 << 20;

/// Bytes examined per attempt (checksums plus sizing reads): at most twice the cap.
pub(crate) fn examine_budget(cap: u64) -> u64 {
    cap.saturating_mul(2)
}

const fn ceil_div(a: usize, b: usize) -> u64 {
    a.div_ceil(b) as u64
}

/// Bytes per encoded manifest byte, from `size_of` over the encoding's least sizes
/// (`SEGMENT_BYTES`, `RETIRED_BYTES`, `RUN_BYTES`):
/// - A1 (`K_READ`): the chain's words (1), its page list (at most 1), the decode (the largest
///   in-memory to encoded ratio of an entry, a retired entry or a run) and `check_runs`' two
///   sorted copies of the runs (2);
/// - A2 (`K_PLAN`): per segment entry, its run, member, rejection key, group slot, barrier and
///   trace slot;
/// - A4 (`K_CLAIM`): A1 at the size the claim's hold reads, plus `minus`' boundary cuts (2) and
///   its output (1);
/// - A6 (`K_SWAP`): the swap's decode and `claim_for_swap`'s (2 × A1), the replaced entries (1),
///   `combine`'s cuts (2), two encodings (2), the padded bytes (1) and `check_runs` (2).
pub(crate) const K_READ: u64 = {
    let seg = ceil_div(std::mem::size_of::<SegmentEntry>(), crate::page::manifest::SEGMENT_BYTES);
    let ret = ceil_div(std::mem::size_of::<crate::page::manifest::Retired>(), crate::page::manifest::RETIRED_BYTES);
    let run = ceil_div(std::mem::size_of::<(u32, u32)>(), crate::page::manifest::RUN_BYTES);
    let decode = if seg > ret { seg } else { ret };
    1 + 1 + (if decode > run { decode } else { run }) + 2
};
pub(crate) const K_PLAN: u64 = ceil_div(
    std::mem::size_of::<Run>() + 8 + std::mem::size_of::<RejectionKey>() + 16 + std::mem::size_of::<Vec<usize>>() + 8 + 8 + 8,
    crate::page::manifest::SEGMENT_BYTES,
);
pub(crate) const K_CLAIM: u64 = K_READ + 3;
pub(crate) const K_SWAP: u64 = 2 * K_READ + 8;

/// The memory a merge may use: `maintenance_work_mem` in bytes (checked).
pub(crate) fn budget() -> u64 {
    // SAFETY: a plain read of a GUC.
    let kb = unsafe { pg_sys::maintenance_work_mem };
    (kb.max(0) as u64).saturating_mul(1024)
}

/// R14: the one admission test, for selection, the second check and the test helpers alike:
/// estimate + FIXED_BYTES ≤ budget. Nothing it reads is measured (I31).
pub(crate) fn admits(estimate: u64, budget: u64) -> bool {
    estimate.checked_add(FIXED_BYTES).is_some_and(|n| n <= budget)
}

/// R14's AM classes A1–A6 for a run: its inputs' metadata (A3), the attempt's other new mappings
/// (A3), and the manifest terms at `manifest_bytes` encoded (A1, A2, A4, A6), with A5's claim
/// runs and output page list at the cap; None on overflow. A run's estimate is
/// `PreparedMerge::estimate()` + this.
pub(crate) fn am_bytes(inputs_metadata: u64, new_mappings: u64, manifest_bytes: u64, cap: u64) -> Option<u64> {
    let e = manifest_bytes;
    let per_byte = K_READ.checked_add(K_PLAN)?.checked_add(K_CLAIM)?.checked_add(K_SWAP)?;
    let pages = |b: u64| b.div_ceil(CAPACITY as u64);
    per_byte
        .checked_mul(e)?
        .checked_add(inputs_metadata)?
        .checked_add(new_mappings)?
        .checked_add(pages(cap).checked_mul(12)?)?
        .checked_add(pages(e).checked_mul(12)?)
}

/// I39: planning's own cost at a manifest of `manifest_bytes` encoded bytes (A1, A2), admitted
/// before any candidate is looked at. A refusal here defers the attempt's planning
/// (`DeferredPlanning`); it is never a candidate's `OverBudget`, and it prepares nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanningRefused {
    /// E > INSERT_MANIFEST_BYTES, whatever the budget.
    ManifestTooLarge { manifest_bytes: u64 },
    /// (K_READ + K_PLAN) × E + FIXED_BYTES over the budget.
    OverBudget { need: Option<u64>, budget: u64 },
}

pub(crate) fn planning(manifest_bytes: u64, budget: u64) -> Result<(), PlanningRefused> {
    if manifest_bytes > INSERT_MANIFEST_BYTES {
        return Err(PlanningRefused::ManifestTooLarge { manifest_bytes });
    }
    let cost = (K_READ + K_PLAN).checked_mul(manifest_bytes);
    match cost {
        Some(c) if admits(c, budget) => Ok(()),
        _ => Err(PlanningRefused::OverBudget { need: cost.and_then(|c| c.checked_add(FIXED_BYTES)), budget }),
    }
}

/// A run's admission refused (I37).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The manifest grew past INSERT_MANIFEST_BYTES since planning (or was past it).
    ManifestTooLarge { manifest_bytes: u64 },
    /// estimate + AM terms + FIXED_BYTES over the budget (None: overflow).
    OverBudget { need: Option<u64> },
}

/// I37: an admitted run's admission, owned and immutable from planning to the swap: the budget it
/// was admitted under, the cap, the engine's estimate (taken before `assemble` consumes the
/// prepared merge), the AM inputs, and the run as `MergeInput`s (no borrow of a decoded
/// manifest). Both checks, at planning and again before the swap (the claim's, in Task 10), are
/// `check` over the manifest's size then.
#[derive(Clone, Debug)]
pub(crate) struct Admission {
    budget: u64,
    cap: u64,
    estimate: u64,
    inputs_metadata: u64,
    new_mappings: u64,
    inputs: Vec<MergeInput>,
}

impl Admission {
    pub(crate) fn new(budget: u64, cap: u64, estimate: u64, inputs_metadata: u64, new_mappings: u64, inputs: Vec<MergeInput>) -> Admission {
        Admission { budget, cap, estimate, inputs_metadata, new_mappings, inputs }
    }

    pub(crate) fn inputs(&self) -> &[MergeInput] {
        &self.inputs
    }

    /// The output's limit the run was admitted with (A5's term).
    pub(crate) fn cap(&self) -> u64 {
        self.cap
    }

    /// The check, at a manifest of `manifest_bytes` encoded bytes: Ok with the run's whole
    /// estimate (engine + AM, without FIXED_BYTES).
    pub(crate) fn check(&self, manifest_bytes: u64) -> Result<u64, Refused> {
        if manifest_bytes > INSERT_MANIFEST_BYTES {
            return Err(Refused::ManifestTooLarge { manifest_bytes });
        }
        let need = am_bytes(self.inputs_metadata, self.new_mappings, manifest_bytes, self.cap).and_then(|a| a.checked_add(self.estimate));
        match need {
            Some(n) if admits(n, self.budget) => Ok(n),
            _ => Err(Refused::OverBudget { need }),
        }
    }
}

// ---- the continuation (I4, I12, I20) ----

/// A run's rejection, kept while its key matches: its inputs (chain id, exclusion chain id) fix
/// its members, so a change of cap or target that changes a run changes its key. No budget in it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RejectionKey {
    index: pg_sys::Oid,
    incarnation: u64,
    inputs: Vec<(u64, u64)>,
    schema: bitbm25::SchemaId,
}

impl RejectionKey {
    pub(crate) fn of(index: pg_sys::Oid, incarnation: u64, entries: &[SegmentEntry], run: &Run, schema: bitbm25::SchemaId) -> RejectionKey {
        let inputs = run.members.iter().map(|&i| (entries[i].chain.chain_id, entries[i].exclusion.map_or(0, |c| c.chain_id))).collect();
        RejectionKey { index, incarnation, inputs, schema }
    }
}

/// The continuation, backend-local, for the 8 indexes planned most recently: `misses`
/// (NotCached, Damaged) by chain id across generations, and `over` by key: a run's engine
/// estimate or the lower bound it was refused at (`prepare_bound`, u64::MAX on overflow), and its
/// inputs' metadata bytes. A run in `over` is asked `admits` again with the attempt's current AM
/// terms, exactly as a fresh decision would be, and prepared again only if it now fits.
#[derive(Default)]
pub(crate) struct Rejections {
    misses: HashMap<(pg_sys::Oid, u64), HashSet<u64>>,
    over: HashMap<RejectionKey, (u64, u64)>,
    recent: Vec<pg_sys::Oid>,
}

/// Indexes whose rejections are kept.
const REMEMBERED_INDEXES: usize = 8;

impl Rejections {
    /// `index` planned now: the most recent; past the 8 most recent, the oldest one's rejections go.
    pub(crate) fn planned(&mut self, index: pg_sys::Oid) {
        self.recent.retain(|&o| o != index);
        self.recent.push(index);
        if self.recent.len() > REMEMBERED_INDEXES {
            let gone = self.recent.remove(0);
            self.misses.retain(|k, _| k.0 != gone);
            self.over.retain(|k, _| k.index != gone);
        }
    }

    pub(crate) fn miss(&mut self, index: pg_sys::Oid, incarnation: u64, chain_id: u64) {
        self.misses.entry((index, incarnation)).or_default().insert(chain_id);
    }

    pub(crate) fn missed(&self, index: pg_sys::Oid, incarnation: u64, chain_id: u64) -> bool {
        self.misses.get(&(index, incarnation)).is_some_and(|m| m.contains(&chain_id))
    }

    /// The wrap: an attempt reached the end of its candidates.
    pub(crate) fn clear_misses(&mut self, index: pg_sys::Oid, incarnation: u64) {
        self.misses.remove(&(index, incarnation));
    }

    /// Entries gone from the manifest drop their misses.
    pub(crate) fn keep_misses(&mut self, index: pg_sys::Oid, incarnation: u64, live: &[SegmentEntry]) {
        if let Some(m) = self.misses.get_mut(&(index, incarnation)) {
            m.retain(|id| live.iter().any(|e| e.chain.chain_id == *id));
        }
    }

    pub(crate) fn over(&mut self, key: RejectionKey, estimate: u64, inputs_metadata: u64) {
        self.over.insert(key, (estimate, inputs_metadata));
    }

    pub(crate) fn remembered(&self, key: &RejectionKey) -> Option<(u64, u64)> {
        self.over.get(key).copied()
    }

    pub(crate) fn forget(&mut self, key: &RejectionKey) {
        self.over.remove(key);
    }

    pub(crate) fn over_count(&self, index: pg_sys::Oid) -> usize {
        self.over.keys().filter(|k| k.index == index).count()
    }
}

thread_local! {
    /// This backend's continuation.
    pub(crate) static REJECTIONS: std::cell::RefCell<Rejections> = std::cell::RefCell::new(Rejections::default());
}

// ---- planning an inserter's merge (the parts Task 9 owns; Task 10 adds the attempt) ----

/// What planning decided.
#[derive(Debug)]
pub(crate) enum Planned {
    /// Planning itself refused (I39): nothing looked at, nothing prepared.
    Deferred(PlanningRefused),
    /// Runs looked at; the first admitted (if any) with its admission and prepared merge.
    Runs { runs: Vec<Run>, prepares: usize, admitted: Option<(usize, Admission)> },
}

/// The engine's prepared merge of an admitted run, beside `Planned` (not Debug), with the scratch
/// directory it assembles under (removed when dropped).
pub(crate) struct Prepared {
    pub(crate) merge: bitbm25::PreparedMerge,
    pub(crate) scratch: crate::build::TempDir,
}

/// Plans an inserter's merge of `entries` (the manifest at `manifest_bytes` encoded bytes) under
/// `budget`: planning's own admission first (I39), then the candidates newest first; for each,
/// the continuation, a map of every input that exists (no build; a miss is `NotCached`), the
/// engine's lower bound, each input checksummed (R31; within `examine_budget`), then at most
/// INSERT_PREPARE_LIMIT `prepare` calls, INSERT_PROBE_LIMIT probes and INSERT_MAP_LIMIT maps; the first run whose
/// whole estimate is admitted is returned with its `Admission` (I37). Every run refused for
/// budget is remembered (`Rejections::over`).
pub(crate) fn plan(index: &PgRelation, desc: &Arc<Descriptor>, incarnation: u64, entries: &[SegmentEntry], manifest_bytes: u64, budget: u64) -> (Planned, Option<Prepared>) {
    if let Err(r) = planning(manifest_bytes, budget) {
        return (Planned::Deferred(r), None);
    }
    let o = crate::options::from_relation(index);
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let target = match (&desc.ranges, o.target_segment_count) {
        (None, Some(t)) => t as usize,
        _ => 0,
    };
    let oid = index.oid();
    let schema = desc.id();
    REJECTIONS.with(|r| {
        let mut r = r.borrow_mut();
        r.planned(oid);
        r.keep_misses(oid, incarnation, entries);
    });
    let barriers: Vec<usize> = (0..entries.len()).filter(|&i| REJECTIONS.with(|r| r.borrow().missed(oid, incarnation, entries[i].chain.chain_id))).collect();
    let groups = Groups { members: vec![(0..entries.len()).collect()], barriers };
    let mut runs = candidates(entries, &groups, cap, o.dead_percent_threshold, target, Who::Inserter);
    let (mut prepares, mut probes, mut maps, mut examined) = (0, 0, 0, 0u64);
    let mut wrapped = true;
    'runs: for (k, run) in runs.iter_mut().enumerate() {
        if run.rejected.is_some() {
            continue;
        }
        let key = RejectionKey::of(oid, incarnation, entries, run, schema);
        // the output's limit: the index's cap, or twice the inputs (past it the merge stops,
        // `merge-scratch-limit`, never growing past what was admitted)
        let cap_bytes = cap.unwrap_or(run.bytes.saturating_mul(2));
        let mut segs = Vec::new();
        for &i in &run.members {
            if probes == INSERT_PROBE_LIMIT || maps == INSERT_MAP_LIMIT {
                wrapped = false;
                break 'runs;
            }
            probes += 1;
            match crate::cache::map_existing(index, incarnation, &entries[i]) {
                Some(s) => {
                    maps += 1;
                    segs.push(s);
                }
                None => {
                    REJECTIONS.with(|r| r.borrow_mut().miss(oid, incarnation, entries[i].chain.chain_id));
                    run.rejected = Some(Reason::NotCached);
                    continue 'runs;
                }
            }
        }
        let metadata: u64 = segs.iter().map(|s| s.held_metadata_bytes().unwrap_or(u64::MAX)).fold(0u64, u64::saturating_add);
        let inputs: Vec<MergeInput> = run.members.iter().map(|&i| MergeInput::of(&entries[i])).collect();
        let admission = |estimate: u64| Admission::new(budget, cap_bytes, estimate, metadata, 0, inputs.clone());
        // a remembered refusal is asked again with this attempt's terms, unprepared
        if let Some((estimate, _)) = REJECTIONS.with(|r| r.borrow().remembered(&key)) {
            if admission(estimate).check(manifest_bytes).is_err() {
                run.rejected = Some(Reason::OverBudget);
                continue;
            }
        }
        let parts: Vec<bitbm25::Part> = segs.iter().map(|s| bitbm25::Part::new(s.clone(), None)).collect();
        let merge = || bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(desc), parts.clone()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let bound = merge().prepare_bound().unwrap_or(u64::MAX);
        if admission(bound).check(manifest_bytes).is_err() {
            REJECTIONS.with(|r| r.borrow_mut().over(key, bound, metadata));
            run.rejected = Some(Reason::OverBudget);
            continue;
        }
        // R31: the inputs are merged from mappings proved to hold their bytes, within the
        // attempt's examine budget; a damaged file is removed (the inserter builds none)
        for (s, &i) in segs.iter().zip(&run.members) {
            examined = examined.saturating_add(entries[i].chain.bytes);
            if examined > examine_budget(cap_bytes) {
                wrapped = false;
                break 'runs;
            }
            match crate::cache::checksum_matches(s, &entries[i], &crate::diag::engine_interrupt) {
                Some(true) => {}
                Some(false) => {
                    crate::cache::remove_damaged(index, incarnation, &entries[i]);
                    REJECTIONS.with(|r| r.borrow_mut().miss(oid, incarnation, entries[i].chain.chain_id));
                    run.rejected = Some(Reason::Damaged);
                    continue 'runs;
                }
                None => pgrx::check_for_interrupts(),
            }
        }
        if prepares == INSERT_PREPARE_LIMIT {
            wrapped = false;
            break;
        }
        prepares += 1;
        let scratch = crate::build::scratch_dir(
            // SAFETY: the index's catalog row.
            unsafe { (*(*index.as_ptr()).rd_rel).reltablespace },
        );
        let prepared = merge().scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let estimate = prepared.estimate().unwrap_or(u64::MAX);
        let a = admission(estimate);
        if a.check(manifest_bytes).is_err() {
            REJECTIONS.with(|r| r.borrow_mut().over(key, estimate, metadata));
            run.rejected = Some(Reason::OverBudget);
            continue;
        }
        REJECTIONS.with(|r| r.borrow_mut().forget(&key));
        return (Planned::Runs { runs: runs.clone(), prepares, admitted: Some((k, a)) }, Some(Prepared { merge: prepared, scratch }));
    }
    if wrapped {
        // the wrap: every candidate looked at, so the misses are asked again next time
        REJECTIONS.with(|r| r.borrow_mut().clear_misses(oid, incarnation));
    }
    (Planned::Runs { runs, prepares, admitted: None }, None)
}

// ---- the prepared path ----

/// What `merge_run` ended as (Task 10's attempt adds its other outcomes and counts each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Merged,
    /// Planning, or the second admission check, deferred the merge (I37, I39).
    DeferredPlanning,
    /// The output passed the cap (`merge-scratch-limit`): nothing written.
    OutputOverCap,
    /// The swap refused it: an input or its exclusion changed (R8).
    Refused,
}

/// The inserter's merge of an admitted run (P6: VACUUM keeps W0's unprepared entry): assembles
/// the prepared merge into memory (its output limit the admission's cap), writes it through W0's
/// `write_exact` (Task 10 claims exactly instead), then under the structure lock checks the
/// admission again at the manifest's size then (I37) and publishes a `ReplaceSegments` of the
/// admission's inputs, which the swap refuses if any changed (R8). A refusal at either check
/// leaves the written pages unused and the index as it was.
pub(crate) fn merge_run(index: &PgRelation, desc: &Arc<Descriptor>, prepared: Prepared, admission: &Admission, _guard: &MergeGuard) -> Outcome {
    let _ = desc;
    let raise = |e: std::io::Error| -> ! { crate::diag::raise_engine(e, crate::diag::EngineAt::Other) };
    let Prepared { merge: p, scratch: _scratch } = prepared;
    let assembled = match p.output_limit(admission.cap()).assemble() {
        Ok(a) => a,
        Err(e) if e.kind() == std::io::ErrorKind::StorageFull => return Outcome::OutputOverCap,
        Err(e) => raise(e),
    };
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(assembled.len() as usize).unwrap_or_else(|_| crate::diag::out_of_memory(format!("bitbm25 index {}: a merge's output of {} bytes", index.name(), assembled.len())));
    let info = assembled.info();
    assembled.copy_to(&mut bytes, &crate::diag::engine_interrupt).unwrap_or_else(|e| raise(e));
    let (chain, crc, claim) = crate::page::chain::write_exact(index, crate::page::stamp::Kind::Segment, &bytes, || ());
    let output = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: claim.written() };
    let guard = crate::page::manifest::structure_lock(index, true).expect("waited for");
    let meta = crate::page::meta::read_meta(index);
    let unused = |c: crate::page::alloc::Claim| crate::page::alloc::Claim { unused: c.pages.clone(), ..c };
    if admission.check(meta.manifest.bytes).is_err() {
        // the second check refused: the written pages go back, nothing else changes
        crate::page::manifest::swap(index, crate::page::manifest::Delta::ReplaceSegments { inputs: Vec::new(), output: None, claims: vec![unused(claim)] });
        drop(guard);
        return Outcome::DeferredPlanning;
    }
    let swapped = crate::page::manifest::swap(index, crate::page::manifest::Delta::ReplaceSegments { inputs: admission.inputs().to_vec(), output: Some(output), claims: vec![claim] });
    drop(guard);
    if swapped.refused {
        Outcome::Refused
    } else {
        Outcome::Merged
    }
}
