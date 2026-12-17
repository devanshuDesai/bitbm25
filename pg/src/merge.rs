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
/// - A1 (`K_READ`): the chain's words (2: they grow to the chain's bytes, never past, and while
///   they grow hold the old block and the new: `chain::grow`), its page list (at most 1), the
///   decode (the largest in-memory to encoded ratio of an entry, a retired entry or a run) and
///   `check_runs`' two sorted copies of the runs (2);
/// - A2 (`K_PLAN`): per segment entry, its run, member, rejection key, group slot, barrier and
///   trace slot;
/// - A4 (`K_CLAIM`): A1 at the size the claim's hold reads, plus `minus`' boundary cuts (2) and
///   its output (1), both reserved exactly (`Runs::combine`);
/// - A6 (`K_SWAP`): the swap's decode and `claim_for_swap`'s (2 × A1), the replaced entries (1),
///   `combine`'s cuts (2), two encodings (2), the padded bytes (1) and `check_runs` (2).
pub(crate) const K_READ: u64 = {
    let seg = ceil_div(std::mem::size_of::<SegmentEntry>(), crate::page::manifest::SEGMENT_BYTES);
    let ret = ceil_div(std::mem::size_of::<crate::page::manifest::Retired>(), crate::page::manifest::RETIRED_BYTES);
    let run = ceil_div(std::mem::size_of::<(u32, u32)>(), crate::page::manifest::RUN_BYTES);
    let decode = if seg > ret { seg } else { ret };
    2 + 1 + (if decode > run { decode } else { run }) + 2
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
    /// A3: planning's cost, the metadata the attempt's mappings hold and this file's header
    /// (`Segment::metadata_bytes`, read from its bytes before anything is built), with
    /// FIXED_BYTES, over the budget.
    Header { chain_id: u64, need: Option<u64>, budget: u64 },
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

/// Task 9's bridge: `merge_run` copies the assembled output into memory before W0's
/// `write_exact` writes it, a buffer of up to the cap, charged with the run (F2). Task 10's
/// streaming copy (`Writing::copy`, 1 MiB at a time) removes the term.
const BRIDGE_OUTPUT: bool = true;

impl Admission {
    /// `new_mappings`: the metadata of the attempt's other new mappings (not the run's inputs,
    /// which `inputs_metadata` counts whoever opened them).
    pub(crate) fn new(budget: u64, cap: u64, estimate: u64, inputs_metadata: u64, new_mappings: u64, inputs: Vec<MergeInput>) -> Admission {
        Admission { budget, cap, estimate, inputs_metadata, new_mappings, inputs }
    }

    /// The bridge's output buffer (at most the cap), while `merge_run` copies into memory.
    fn bridge(&self) -> u64 {
        if BRIDGE_OUTPUT {
            self.cap
        } else {
            0
        }
    }

    pub(crate) fn inputs(&self) -> &[MergeInput] {
        &self.inputs
    }

    /// The output's limit the run was admitted with (A5's term).
    pub(crate) fn cap(&self) -> u64 {
        self.cap
    }

    /// The check, at a manifest of `manifest_bytes` encoded bytes: Ok with the run's whole
    /// estimate (engine + AM + the bridge's buffer, without FIXED_BYTES).
    pub(crate) fn check(&self, manifest_bytes: u64) -> Result<u64, Refused> {
        if manifest_bytes > INSERT_MANIFEST_BYTES {
            return Err(Refused::ManifestTooLarge { manifest_bytes });
        }
        let need = am_bytes(self.inputs_metadata, self.new_mappings, manifest_bytes, self.cap).and_then(|a| a.checked_add(self.estimate)).and_then(|n| n.checked_add(self.bridge()));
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

    /// What `live` (the manifest at `incarnation`) no longer fixes goes (F5): a miss whose entry
    /// left it, a refused run any of whose inputs (chain id and exclusion) left it, and every
    /// rejection of the index's other incarnations. So `over` holds at most the runs the current
    /// entries can form, however many flushes went by.
    pub(crate) fn keep(&mut self, index: pg_sys::Oid, incarnation: u64, live: &[SegmentEntry]) {
        let current: HashSet<(u64, u64)> = live.iter().map(|e| (e.chain.chain_id, e.exclusion.map_or(0, |c| c.chain_id))).collect();
        let chains: HashSet<u64> = current.iter().map(|c| c.0).collect();
        self.misses.retain(|k, m| {
            m.retain(|id| k.0 != index || chains.contains(id));
            k.0 != index || k.1 == incarnation
        });
        self.over.retain(|k, _| k.index != index || (k.incarnation == incarnation && k.inputs.iter().all(|i| current.contains(i))));
    }

    /// Keeps of `index`'s refused runs only those among `runs` (the candidates now): a run no
    /// longer a candidate is never asked again until it is one, so `over` holds at most the
    /// candidates' count, however many flushes went by (F5).
    pub(crate) fn keep_runs(&mut self, index: pg_sys::Oid, runs: &HashSet<RejectionKey>) {
        self.over.retain(|k, _| k.index != index || runs.contains(k));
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

/// The inserter's cap (spec §4.3, R27, M22): min(4 × flush_bytes, max_merged_segment_size × 1024),
/// in checked u64 bytes, computed once per attempt; a term that overflows limits nothing. It
/// splits the candidates, bounds the examination (`examine_budget`), A5's page list and the
/// output (`output_limit`); the scratch limit is twice it (`scratch_limit`).
pub(crate) fn insert_cap(flush_bytes: u64, max_merged_kb: Option<u64>) -> u64 {
    let four = flush_bytes.checked_mul(4).unwrap_or(u64::MAX);
    max_merged_kb.and_then(|kb| kb.checked_mul(1024)).map_or(four, |m| m.min(four))
}

/// A prepared merge's scratch limit: twice the cap (checked; saturating at u64::MAX).
pub(crate) fn scratch_limit(cap: u64) -> u64 {
    cap.checked_mul(2).unwrap_or(u64::MAX)
}

/// The limit an attempt ran into (F5): planning stopped there, and the attempt is deferred, not
/// `no_run` (Task 10's `deferred_planning`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    Probes,
    Maps,
    Prepares,
    Examined,
}

/// What planning decided.
#[derive(Debug)]
pub(crate) enum Planned {
    /// Planning itself refused (I39), or a header it would have built (A3): nothing prepared.
    Deferred(PlanningRefused),
    /// The stop said stop; nothing unchecked is ever taken for verified (R31).
    Interrupted,
    /// Runs looked at; the first admitted (if any) with its admission and prepared merge. With
    /// `limit` set and none admitted, the attempt stopped at that limit (deferred, not `no_run`).
    Runs { runs: Vec<Run>, prepares: usize, admitted: Option<(usize, Admission)>, limit: Option<Limit> },
}

/// The engine's prepared merge of an admitted run, beside `Planned` (not Debug), with the scratch
/// directory it assembles under (removed when dropped).
pub(crate) struct Prepared {
    pub(crate) merge: bitbm25::PreparedMerge,
    pub(crate) scratch: crate::build::TempDir,
}

/// Why examining stopped short of an answer.
enum Halt {
    Limit(Limit),
    Deferred(PlanningRefused),
    Stopped,
}

/// One entry examined: its verified mapping, the metadata it holds, and whether this attempt
/// opened it.
#[derive(Clone)]
struct Held {
    seg: bitbm25::Segment,
    metadata: u64,
    new: bool,
}

enum Examined {
    Ready(Held),
    /// No cache file to map (the inserter never builds one), or one whose header doesn't open.
    Missing,
    /// A file whose bytes are not its segment's: removed.
    Damaged,
}

/// An attempt's planning state (R19's limits, R31's verification, A3's mappings).
struct Examiner<'a> {
    index: &'a PgRelation,
    incarnation: u64,
    budget: u64,
    /// Planning's own cost at this manifest (A1, A2), admitted first.
    planning: u64,
    cap: u64,
    stop: fn() -> bool,
    probes: usize,
    maps: usize,
    examined: u64,
    /// The metadata of the mappings this attempt opened and holds (A3).
    held_new: u64,
    seen: HashMap<usize, Held>,
}

impl Examiner<'_> {
    /// `bytes` more examined (checksums and sizing reads), within twice the cap.
    fn charge(&mut self, bytes: u64) -> Result<(), Halt> {
        match self.examined.checked_add(bytes) {
            Some(n) if n <= examine_budget(self.cap) => {
                self.examined = n;
                Ok(())
            }
            _ => Err(Halt::Limit(Limit::Examined)),
        }
    }

    /// Entry `i`'s verified mapping (R31): this attempt's own, the backend's slot (checksummed
    /// first if a query mapped it), or the file mapped, its header admitted from its bytes before
    /// anything is built from them (A3), then checksummed. A checksum the stop cut short is never
    /// taken for verified.
    fn examine(&mut self, entries: &[SegmentEntry], i: usize) -> Result<Examined, Halt> {
        if let Some(h) = self.seen.get(&i) {
            return Ok(Examined::Ready(h.clone()));
        }
        let e = &entries[i];
        let stop = self.stop;
        if let Some((seg, verified, token)) = crate::view::slot_segment(self.index, self.incarnation, e.chain.chain_id) {
            if !verified {
                self.charge(e.chain.bytes)?;
                match crate::cache::checksum_matches(&seg, e, &stop) {
                    None => return Err(Halt::Stopped),
                    Some(false) => {
                        drop(seg);
                        crate::view::drop_slot(self.index, self.incarnation, e.chain.chain_id);
                        crate::cache::remove_damaged(self.index, self.incarnation, e);
                        return Ok(Examined::Damaged);
                    }
                    Some(true) => crate::view::mark_verified(self.index, self.incarnation, e.chain.chain_id, token),
                }
            }
            // held before this attempt: in its base, not its growth
            let h = Held { metadata: seg.held_metadata_bytes().unwrap_or(0), seg, new: false };
            self.seen.insert(i, h.clone());
            return Ok(Examined::Ready(h));
        }
        if self.probes >= INSERT_PROBE_LIMIT {
            return Err(Halt::Limit(Limit::Probes));
        }
        if self.maps >= INSERT_MAP_LIMIT {
            return Err(Halt::Limit(Limit::Maps));
        }
        if self.examined.checked_add(e.chain.bytes).is_none_or(|n| n > examine_budget(self.cap)) {
            return Err(Halt::Limit(Limit::Examined));
        }
        self.probes += 1;
        let Some((bytes, file)) = crate::cache::map_raw(self.index, self.incarnation, e) else { return Ok(Examined::Missing) };
        let Ok(metadata) = bitbm25::Segment::metadata_bytes((*bytes).as_ref()) else { return Ok(Examined::Missing) };
        let need = self.planning.checked_add(self.held_new).and_then(|n| n.checked_add(metadata));
        if !need.is_some_and(|n| admits(n, self.budget)) {
            return Err(Halt::Deferred(PlanningRefused::Header { chain_id: e.chain.chain_id, need: need.and_then(|n| n.checked_add(FIXED_BYTES)), budget: self.budget }));
        }
        self.maps += 1;
        let Ok(seg) = bitbm25::Segment::from_bytes(bytes) else { return Ok(Examined::Missing) };
        self.charge(e.chain.bytes)?;
        match crate::cache::checksum_matches(&seg, e, &stop) {
            None => Err(Halt::Stopped),
            Some(false) => {
                drop(seg);
                crate::cache::remove_damaged(self.index, self.incarnation, e);
                Ok(Examined::Damaged)
            }
            Some(true) => {
                crate::view::put_verified(self.index, self.incarnation, e, seg.clone(), file);
                self.held_new = self.held_new.saturating_add(metadata);
                let h = Held { seg, metadata, new: true };
                self.seen.insert(i, h.clone());
                Ok(Examined::Ready(h))
            }
        }
    }

    /// The merge groups (R19, F3): without `partition_by` one group, the entries with a
    /// remembered miss its barriers; with it, each entry's group from its verified mapping's key
    /// bounds (newest first, within the limits), as VACUUM's `merge_groups` does. An entry whose
    /// bounds aren't known (a miss, a damaged file, or past a limit) is a barrier in every group,
    /// so no run crosses it. A segment whose bounds tell no group stands alone.
    fn groups(&mut self, entries: &[SegmentEntry], desc: &Descriptor, oid: pg_sys::Oid) -> Result<(Groups, Option<Limit>), Halt> {
        let incarnation = self.incarnation;
        let missed = |i: usize| REJECTIONS.with(|r| r.borrow().missed(oid, incarnation, entries[i].chain.chain_id));
        let n = entries.len();
        let Some(ranges) = &desc.ranges else {
            let mut barriers = Vec::new();
            for i in 0..n {
                if i % 64 == 63 && (self.stop)() {
                    return Err(Halt::Stopped);
                }
                if missed(i) {
                    barriers.push(i);
                }
            }
            return Ok((Groups { members: vec![(0..n).collect()], barriers }, None));
        };
        let cols = desc.key_columns();
        let mut by: std::collections::BTreeMap<crate::descriptor::Group, Vec<usize>> = std::collections::BTreeMap::new();
        let (mut alone, mut unknown, mut limit) = (Vec::new(), Vec::new(), None);
        for (k, i) in (0..n).rev().enumerate() {
            if k % 64 == 63 && (self.stop)() {
                return Err(Halt::Stopped);
            }
            if limit.is_some() || missed(i) {
                unknown.push(i);
                continue;
            }
            match self.examine(entries, i) {
                Ok(Examined::Ready(h)) => {
                    let mut bounds = Vec::with_capacity(cols.len());
                    for &c in &cols {
                        match h.seg.column_bounds_with(c as u16, &self.stop) {
                            Ok(b) => bounds.push(b),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Err(Halt::Stopped),
                            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
                        }
                    }
                    match ranges.group(&bounds) {
                        Some(g) => by.entry(g).or_default().push(i),
                        None => alone.push(i),
                    }
                }
                Ok(Examined::Missing | Examined::Damaged) => {
                    REJECTIONS.with(|r| r.borrow_mut().miss(oid, incarnation, entries[i].chain.chain_id));
                    unknown.push(i);
                }
                Err(Halt::Limit(l)) => {
                    limit = Some(l);
                    unknown.push(i);
                }
                Err(h) => return Err(h),
            }
        }
        unknown.sort_unstable();
        let members = by
            .into_values()
            .map(|mut m| {
                m.extend(&unknown);
                m.sort_unstable();
                m
            })
            .chain(alone.into_iter().map(|i| vec![i]))
            .collect();
        Ok((Groups { members, barriers: unknown }, limit))
    }
}

/// Plans an inserter's merge of `index` at `meta` under `budget`, `stop` polled throughout (Task
/// 10 passes its held region's pending check):
/// 1. planning's own cost at the encoded manifest's size is admitted before it is decoded (A1,
///    A2; I39), then the manifest is read;
/// 2. the backend's slots and rejections drop what no current entry holds (`cache::prune_slots`);
/// 3. the merge groups (F3) and `candidates` under the insert cap (F4);
/// 4. newest first: a run whose remembered refusal still refuses at this attempt's terms is left
///    before anything is opened (F5); then each input's verified mapping (`Examiner::examine`:
///    A3's header admission, R31's checksum), the engine's lower bound, the sizing read charged,
///    and `prepare`, each admitted (R14); a refusal for budget is remembered.
///
/// The first run admitted is returned with its owned `Admission` (I37) and prepared merge. A
/// limit reached first is `Planned::Runs { limit: Some(..) }` (deferred); every candidate looked
/// at with none admitted (the wrap) clears the misses.
pub(crate) fn plan(index: &PgRelation, desc: &Arc<Descriptor>, meta: &crate::page::meta::Meta, budget: u64, stop: fn() -> bool) -> (Planned, Option<Prepared>) {
    let manifest_bytes = meta.manifest.bytes;
    if let Err(r) = planning(manifest_bytes, budget) {
        return (Planned::Deferred(r), None);
    }
    let entries = crate::page::manifest::read_manifest(index, meta).segments;
    let incarnation = meta.incarnation;
    let o = crate::options::from_relation(index);
    let cap = insert_cap(crate::options::flush_bytes(index), o.max_merged_segment_kb);
    let target = match (&desc.ranges, o.target_segment_count) {
        (None, Some(t)) => t as usize,
        _ => 0,
    };
    let oid = index.oid();
    let schema = desc.id();
    REJECTIONS.with(|r| r.borrow_mut().planned(oid));
    // C18: what the manifest no longer holds goes from the slots and the rejections
    crate::cache::prune_slots(index, &entries);
    let mut ex = Examiner { index, incarnation, budget, planning: (K_READ + K_PLAN).saturating_mul(manifest_bytes), cap, stop, probes: 0, maps: 0, examined: 0, held_new: 0, seen: HashMap::new() };
    let (groups, mut limit) = match ex.groups(&entries, desc, oid) {
        Ok(g) => g,
        Err(Halt::Deferred(r)) => return (Planned::Deferred(r), None),
        Err(Halt::Stopped) => return (Planned::Interrupted, None),
        Err(Halt::Limit(_)) => unreachable!("grouping records its limit"),
    };
    let mut runs = candidates(&entries, &groups, Some(cap), o.dead_percent_threshold, target, Who::Inserter);
    let keys: HashSet<RejectionKey> = runs.iter().map(|r| RejectionKey::of(oid, incarnation, &entries, r, schema)).collect();
    REJECTIONS.with(|r| r.borrow_mut().keep_runs(oid, &keys));
    drop(keys);
    let mut prepares = 0;
    'runs: for k in 0..runs.len() {
        if k % 64 == 63 && stop() {
            return (Planned::Interrupted, None);
        }
        if runs[k].rejected.is_some() || limit.is_some() {
            continue;
        }
        let run = runs[k].clone();
        let key = RejectionKey::of(oid, incarnation, &entries, &run, schema);
        let inputs: Vec<MergeInput> = run.members.iter().map(|&i| MergeInput::of(&entries[i])).collect();
        // a remembered refusal, asked again with this attempt's terms before anything is opened
        if let Some((estimate, metadata)) = REJECTIONS.with(|r| r.borrow().remembered(&key)) {
            if Admission::new(budget, cap, estimate, metadata, ex.held_new, inputs.clone()).check(manifest_bytes).is_err() {
                runs[k].rejected = Some(Reason::OverBudget);
                continue;
            }
        }
        let mut held = Vec::with_capacity(run.members.len());
        for &i in &run.members {
            match ex.examine(&entries, i) {
                Ok(Examined::Ready(h)) => held.push(h),
                Ok(miss) => {
                    REJECTIONS.with(|r| r.borrow_mut().miss(oid, incarnation, entries[i].chain.chain_id));
                    runs[k].rejected = Some(if matches!(miss, Examined::Damaged) { Reason::Damaged } else { Reason::NotCached });
                    continue 'runs;
                }
                Err(Halt::Limit(l)) => {
                    limit = Some(l);
                    continue 'runs;
                }
                Err(Halt::Deferred(r)) => return (Planned::Deferred(r), None),
                Err(Halt::Stopped) => return (Planned::Interrupted, None),
            }
        }
        let metadata = held.iter().map(|h| h.metadata).fold(0u64, u64::saturating_add);
        let run_new = held.iter().filter(|h| h.new).map(|h| h.metadata).fold(0u64, u64::saturating_add);
        let others = ex.held_new.saturating_sub(run_new);
        let admission = |estimate: u64| Admission::new(budget, cap, estimate, metadata, others, inputs.clone());
        let parts: Vec<bitbm25::Part> = held.iter().map(|h| bitbm25::Part::new(h.seg.clone(), None)).collect();
        let merge = || bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(desc), parts.clone()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let bound = merge().prepare_bound().unwrap_or(u64::MAX);
        if admission(bound).check(manifest_bytes).is_err() {
            REJECTIONS.with(|r| r.borrow_mut().over(key, bound, metadata));
            runs[k].rejected = Some(Reason::OverBudget);
            continue;
        }
        // the sizing pass reads the inputs' term dictionaries: charged at their bytes
        if let Err(Halt::Limit(l)) = ex.charge(run.bytes) {
            limit = Some(l);
            continue;
        }
        if prepares == INSERT_PREPARE_LIMIT {
            limit = Some(Limit::Prepares);
            continue;
        }
        prepares += 1;
        let scratch = crate::build::scratch_dir(
            // SAFETY: the index's catalog row.
            unsafe { (*(*index.as_ptr()).rd_rel).reltablespace },
        );
        let prepared = match merge().scratch(&scratch.0).interrupt(stop).prepare() {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return (Planned::Interrupted, None),
            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        };
        let estimate = prepared.estimate().unwrap_or(u64::MAX);
        let a = admission(estimate);
        if a.check(manifest_bytes).is_err() {
            REJECTIONS.with(|r| r.borrow_mut().over(key, estimate, metadata));
            runs[k].rejected = Some(Reason::OverBudget);
            continue;
        }
        REJECTIONS.with(|r| r.borrow_mut().forget(&key));
        return (Planned::Runs { runs, prepares, admitted: Some((k, a)), limit: None }, Some(Prepared { merge: prepared, scratch }));
    }
    if limit.is_none() {
        // the wrap: every candidate looked at, so the misses are asked again next time
        REJECTIONS.with(|r| r.borrow_mut().clear_misses(oid, incarnation));
    }
    (Planned::Runs { runs, prepares, admitted: None, limit }, None)
}

// ---- the prepared path (test builds: Task 10's attempt replaces this bridge) ----

/// What `merge_run` ended as (Task 10's attempt adds its other outcomes and counts each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Merged,
    /// No run admitted, every candidate looked at.
    NoRun,
    /// Planning, a header, a limit, or a check before the swap deferred the merge (I37, I39).
    DeferredPlanning,
    /// The output passed the cap (`merge-scratch-limit`): nothing written.
    OutputOverCap,
    /// The swap refused it: an input or its exclusion changed (R8).
    Refused,
}

impl Outcome {
    /// Its name as Task 10's counters and the tests spell it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Outcome::Merged => "merged",
            Outcome::NoRun => "no_run",
            Outcome::DeferredPlanning => "deferred_planning",
            Outcome::OutputOverCap => "output_over_cap",
            Outcome::Refused => "refused",
        }
    }
}

/// What a merge took: chain ids, and its claims' pages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) chain_ids: u64,
    pub(crate) pages: crate::page::alloc::Runs,
}

/// How an assembly's failure ends: the output past its limit (`merge-scratch-limit`, by its
/// refusal id) is `OutputOverCap`; anything else (a full disk, an allocation refused, a batch
/// past its bound) is raised by kind (F12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssembleFailure {
    OverCap,
    Raise,
}

pub(crate) fn assemble_failure(e: &std::io::Error) -> AssembleFailure {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) if *id == "merge-scratch-limit" => AssembleFailure::OverCap,
        _ => AssembleFailure::Raise,
    }
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run by `merge_run` after its output is written, before it takes the structure lock
    /// (a manifest grown in between).
    pub(crate) static BEFORE_SWAP: std::cell::Cell<Option<fn(&PgRelation)>> = const { std::cell::Cell::new(None) };
}

/// The inserter's merge of an admitted run, in test builds only (P6: VACUUM keeps W0's unprepared
/// entry; Task 10 replaces this bridge with `try_claim` and a streaming copy):
/// 1. assembles the prepared merge, its output limit the admission's cap and its scratch limit
///    twice that (`merge-scratch-limit` is `OutputOverCap`, nothing taken);
/// 2. copies the output into memory, a buffer the admission charges (`Admission::bridge`);
/// 3. checks the admission at the manifest's size before it takes a chain id or a claim (R14);
/// 4. writes it through W0's `write_exact` (a chain id and a claim);
/// 5. under the structure lock checks the admission again (I37): refused, the claim stays in this
///    transaction's in-flight record for `ReclaimInFlight` (R7's `Released::Deferred`; Task 10's
///    `alloc::release` returns it), and the manifest is not rewritten; else it publishes a
///    `ReplaceSegments` of the admission's inputs, which the swap refuses if any changed (R8),
///    its claim then published unused.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn merge_run(index: &PgRelation, desc: &Arc<Descriptor>, prepared: Prepared, admission: &Admission, _guard: &MergeGuard) -> (Outcome, Taken) {
    let _ = desc;
    let raise = |e: std::io::Error| -> ! { crate::diag::raise_engine(e, crate::diag::EngineAt::Other) };
    let Prepared { merge: p, scratch: _scratch } = prepared;
    let cap = admission.cap();
    let assembled = match p.output_limit(cap).scratch_limit(scratch_limit(cap)).assemble() {
        Ok(a) => a,
        Err(e) => match assemble_failure(&e) {
            AssembleFailure::OverCap => return (Outcome::OutputOverCap, Taken::default()),
            AssembleFailure::Raise => raise(e),
        },
    };
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(assembled.len() as usize).unwrap_or_else(|_| crate::diag::out_of_memory(format!("bitbm25 index {}: a merge's output of {} bytes", index.name(), assembled.len())));
    let info = assembled.info().clone();
    assembled.copy_to(&mut bytes, &crate::diag::engine_interrupt).unwrap_or_else(|e| raise(e));
    drop(assembled);
    if admission.check(crate::page::meta::read_meta(index).manifest.bytes).is_err() {
        return (Outcome::DeferredPlanning, Taken::default());
    }
    let (chain, crc, claim) = crate::page::chain::write_exact(index, crate::page::stamp::Kind::Segment, &bytes, || ());
    drop(bytes);
    let taken = Taken { chain_ids: 1, pages: claim.pages.clone() };
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_SWAP.with(|h| h.take()) {
        f(index);
    }
    let output = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: claim.written() };
    let guard = crate::page::manifest::structure_lock(index, true).expect("waited for");
    let meta = crate::page::meta::read_meta(index);
    if admission.check(meta.manifest.bytes).is_err() {
        drop(guard);
        // R7's `Released::Deferred`: the claim stays in this transaction's in-flight record for
        // `ReclaimInFlight`, the manifest untouched (Task 10: `alloc::release`)
        return (Outcome::DeferredPlanning, taken);
    }
    let swapped = crate::page::manifest::swap(index, crate::page::manifest::Delta::ReplaceSegments { inputs: admission.inputs().to_vec(), output: Some(output), claims: vec![claim] });
    drop(guard);
    (if swapped.refused { Outcome::Refused } else { Outcome::Merged }, taken)
}

/// What `run_inputs` reports (`test_merge_run`'s columns).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) outcome: Outcome,
    pub(crate) taken: Taken,
    /// The run's whole estimate (engine + AM + the bridge's buffer), admitted or refused at.
    pub(crate) estimate: u64,
    /// The attempt scope's peak above its base (C17).
    pub(crate) heap_peak: u64,
}

/// The entries of `chain_ids`, by manifest position.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
fn positions_of(entries: &[SegmentEntry], chain_ids: &[u64]) -> Vec<usize> {
    chain_ids.iter().map(|id| entries.iter().position(|e| e.chain.chain_id == *id).unwrap_or_else(|| panic!("no segment of chain {id}"))).collect()
}

/// Verified mappings of the entries at `members` and their prepared merge (M12): the engine's
/// estimate and the AM terms at `cap` (the inputs' metadata included), nothing admitted,
/// assembled, claimed or published.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
fn prepare_members(index: &PgRelation, desc: &Arc<Descriptor>, meta: &crate::page::meta::Meta, entries: &[SegmentEntry], members: &[usize], cap: u64) -> (Prepared, u64, u64) {
    let mut ex = Examiner { index, incarnation: meta.incarnation, budget: u64::MAX, planning: 0, cap: u64::MAX / 4, stop: crate::diag::engine_interrupt, probes: 0, maps: 0, examined: 0, held_new: 0, seen: HashMap::new() };
    let held: Vec<Held> = members
        .iter()
        .map(|&i| match ex.examine(entries, i) {
            Ok(Examined::Ready(h)) => h,
            _ => panic!("segment {} has no verified cache file", entries[i].chain.chain_id),
        })
        .collect();
    let metadata = held.iter().map(|h| h.metadata).sum::<u64>();
    let parts: Vec<bitbm25::Part> = held.iter().map(|h| bitbm25::Part::new(h.seg.clone(), None)).collect();
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let merge = bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(desc), parts).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    let prepared = merge.scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    let estimate = prepared.estimate().unwrap_or(u64::MAX);
    let am = am_bytes(metadata, 0, meta.manifest.bytes, cap).unwrap_or(u64::MAX);
    (Prepared { merge: prepared, scratch }, estimate, am)
}

/// `test_prepare_run` (M12): the run of `chain_ids`' estimate, engine and AM terms at the insert
/// cap, prepared from verified mappings and nothing more.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn prepare_estimate(index: &PgRelation, chain_ids: &[u64]) -> u64 {
    let meta = crate::page::meta::read_meta(index);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let entries = crate::page::manifest::read_manifest(index, &meta).segments;
    let o = crate::options::from_relation(index);
    let cap = insert_cap(crate::options::flush_bytes(index), o.max_merged_segment_kb);
    let (_, estimate, am) = prepare_members(index, &desc, &meta, &entries, &positions_of(&entries, chain_ids), cap);
    estimate.saturating_add(am)
}

/// `test_merge_run`: the run of `chain_ids`, from verified mappings, admitted under `budget` with
/// `output_limit` as its cap (refused: `NoRun`, nothing taken) and merged by `merge_run`; with
/// `stale_exclusions` its inputs name exclusions that aren't theirs, so the swap refuses it (R8).
/// The attempt scope opens first (C17).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn run_inputs(index: &PgRelation, chain_ids: &[u64], stale_exclusions: bool, budget: u64, output_limit: u64, guard: &MergeGuard) -> Report {
    let scope = crate::measure::AttemptScope::open();
    let meta = crate::page::meta::read_meta(index);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let entries = crate::page::manifest::read_manifest(index, &meta).segments;
    let members = positions_of(&entries, chain_ids);
    let (prepared, engine, _) = prepare_members(index, &desc, &meta, &entries, &members, output_limit);
    let metadata = members.iter().map(|&i| crate::view::slot_segment(index, meta.incarnation, entries[i].chain.chain_id).and_then(|s| s.0.held_metadata_bytes().ok()).unwrap_or(0)).sum::<u64>();
    let inputs = members.iter().map(|&i| MergeInput { exclusion: if stale_exclusions { Some(u64::MAX) } else { entries[i].exclusion.map(|c| c.chain_id) }, ..MergeInput::of(&entries[i]) }).collect();
    drop(entries);
    let admission = Admission::new(budget, output_limit, engine, metadata, 0, inputs);
    let (outcome, taken, estimate) = match admission.check(meta.manifest.bytes) {
        Err(Refused::OverBudget { need }) => (Outcome::NoRun, Taken::default(), need.unwrap_or(u64::MAX)),
        Err(Refused::ManifestTooLarge { .. }) => (Outcome::DeferredPlanning, Taken::default(), u64::MAX),
        Ok(estimate) => {
            let (o, t) = merge_run(index, &desc, prepared, &admission, guard);
            (o, t, estimate)
        }
    };
    Report { outcome, taken, estimate, heap_peak: scope.peak() as u64 }
}

/// The `terms=` line of the prepared merge of chains `chain_ids` (measure builds; C17, I38): the
/// engine's estimate by class, then the AM terms at the insert cap.
#[cfg(feature = "measure")]
pub(crate) fn estimate_terms(index: &PgRelation, chain_ids: &[u64]) -> String {
    let meta = crate::page::meta::read_meta(index);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let entries = crate::page::manifest::read_manifest(index, &meta).segments;
    let o = crate::options::from_relation(index);
    let cap = insert_cap(crate::options::flush_bytes(index), o.max_merged_segment_kb);
    let (p, _, am) = prepare_members(index, &desc, &meta, &entries, &positions_of(&entries, chain_ids), cap);
    let terms: Vec<String> = p.merge.estimate_terms().into_iter().map(|(c, b)| format!("{c}:{b}")).chain([format!("am:{am}")]).collect();
    format!("terms={}", terms.join(","))
}
