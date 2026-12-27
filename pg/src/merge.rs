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

/// The merge groups (R19): per group its members whose bounds were read, in manifest order, and
/// once for all groups the entries whose bounds weren't, in manifest order: no run of any group
/// crosses one (G1).
#[derive(Clone, Debug, Default)]
pub(crate) struct Groups {
    pub(crate) members: Vec<Vec<usize>>,
    pub(crate) barriers: Vec<usize>,
}

/// A barrier's run: of no merge group.
pub(crate) const NO_GROUP: usize = usize::MAX;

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

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: planning's units of work (an entry grouped, a member or barrier `candidates`
    /// walks, a member walked into a rejection key, a run looked at), counted where each is done: the gaps
    /// `planning_polls_entries` measures between its stop's calls (F11).
    pub(crate) static PLAN_WORK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A unit of planning's work done (tests: `PLAN_WORK`).
#[inline(always)]
fn work() {
    #[cfg(any(test, feature = "pg_test"))]
    PLAN_WORK.with(|w| w.set(w.get() + 1));
}

/// The runs to merge, shared by VACUUM and the inserter: per group the engine's `merge_plan`
/// over each stretch of its members between barriers, a group of several split by the cap (R27).
/// For `Who::Vacuum`: the runs VACUUM's loop acts on, in W0's order (the last run of the last
/// plan group of the last merge group first), untrimmed: VACUUM trims each with its own dynamic
/// count. For `Who::Inserter`: every run, rejected ones kept with their reason (each barrier a run
/// of its own, once), trimmed at the manifest's count, ordered by their newest member, newest
/// first (I4). `poll` is asked once a member or barrier walked; None once it says stop (F11).
/// Each entry is in one run at most, so the runs are reserved at the entries' count (A2).
pub(crate) fn candidates(entries: &[SegmentEntry], groups: &Groups, cap: Option<u64>, threshold: f64, target: usize, who: Who, mut poll: impl FnMut() -> bool) -> Option<Vec<Run>> {
    let live_of = |m: &[usize]| -> u64 { m.iter().map(|&i| entries[i].rows - entries[i].excluded).sum() };
    let run = |group: usize, members: Vec<usize>, rejected: Option<Reason>| Run {
        group,
        newest: *members.last().expect("a run has a member"),
        bytes: members.iter().map(|&i| entries[i].chain.bytes).sum(),
        live: live_of(&members),
        members,
        rejected,
    };
    let barriers = &groups.barriers;
    let is_barrier = |i: usize| barriers.binary_search(&i).is_ok();
    // a barrier between entries a < b
    let parted = |a: usize, b: usize| barriers.get(barriers.partition_point(|&x| x <= a)).is_some_and(|&x| x < b);
    let mut out = Vec::with_capacity(entries.len());
    if who == Who::Inserter {
        for &i in barriers {
            work();
            if poll() {
                return None;
            }
            out.push(run(NO_GROUP, vec![i], Some(Reason::Barrier)));
        }
    }
    for (g, members) in groups.members.iter().enumerate() {
        // the stretches between barriers, each a slice of the group's members (VACUUM has none:
        // it builds every file it needs)
        let mut from = 0;
        for to in 0..=members.len() {
            if to < members.len() {
                work();
                if poll() {
                    return None;
                }
            }
            let cut = to == members.len() || is_barrier(members[to]) || (to > from && parted(members[to - 1], members[to]));
            if !cut {
                continue;
            }
            let stretch = &members[from..to];
            from = if to < members.len() && is_barrier(members[to]) { to + 1 } else { to };
            if stretch.is_empty() {
                continue;
            }
            let stats: Vec<_> = stretch.iter().map(|&i| entries[i].stats()).collect();
            let plan: Vec<Vec<usize>> = bitbm25::merge_plan(&stats, threshold).into_iter().map(|p| p.into_iter().map(|j| stretch[j]).collect()).collect();
            drop(stats);
            // a run a member at most
            let mut runs = Vec::with_capacity(stretch.len());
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
            drop(plan);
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
    Some(out)
}

// ---- admission (R14) ----

/// R14 class A7: GenericXLog's state, the draft's writer and pages, the copy buffer, the extend
/// slots, the held region's state, the stop closures, the metapage copies, allocator overhead and
/// the engine's small structs (`bitbm25::MERGE_FIXED`, 1 MiB of it); itemized in Task 10.
pub(crate) const FIXED_BYTES: u64 = 4 << 20;

/// The heap that one attempt's grouping may add in key columns' bounds kept with their segments
/// (`Examiner::groups`, `Segment::column_bounds_with`), however many segments and key columns it
/// examines: an item of FIXED_BYTES. A column's bounds are kept only up to 1 KiB. What doesn't fit
/// is read in place, and may be kept by a later attempt; what an earlier one kept is in this
/// attempt's base, as the mapping it is kept with is.
pub(crate) const KEPT_BOUNDS_BYTES: usize = 256 << 10;

/// R14 class A7, itemized (`fixed_bytes_itemized`): what each fixed allocation of an attempt can
/// hold at once, from the constant or `size_of` its code uses, so that growing one of them past
/// `FIXED_BYTES` fails a test. Each is an upper bound read off the code:
/// - GenericXLog's state, palloc'd by `GenericXLogStart` (`MAX_GENERIC_XLOG_PAGES` page images and
///   as many deltas of at most `MAX_DELTA_SIZE`, generic_xlog.c:47, 64-69), freed by its `Finish`;
///   a chain page's write and the metapage's update never overlap, but two states are counted;
/// - the draft's writer (`cache::DRAFT_BUFFER`) and the copy's buffer (`bitbm25::COPY_CHUNK`);
/// - two pages (the chain writer's data page and the metapage's encoded bytes);
/// - the `EXTEND_STEP` buffer slots of one `ExtendBufferedRelBy` call;
/// - the held region's and the attempt's own structs (the stop closures capture only references
///   into the attempt);
/// - the metapage's copies: the preview's, the locked update's, one for the claim and one in
///   flight, each its encoded page and a decoded form of at most eight times its bytes (the room
///   rule keeps the encoding within the page);
/// - allocator overhead: each of at most sixteen fixed allocations rounds up to a page and keeps a
///   16-byte header;
/// - the engine's small structs (`bitbm25::MERGE_FIXED`);
/// - a pruning pass's batch of doomed keys (`view::PRUNE_BATCH_BYTES`, Codex M1);
/// - the key columns' bounds that grouping keeps (`KEPT_BOUNDS_BYTES`);
/// - the continuation's list of the indexes it remembers (`Rejections::planned`: at most nine,
///   so a capacity of at most 16, grown from 8 with both held) and planning's copy of it.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn fixed_items() -> Vec<(&'static str, u64)> {
    use std::mem::size_of;

    const GENERIC_XLOG_STATES: u64 = 2;
    const META_COPIES: u64 = 4;
    const DECODED_FACTOR: u64 = 8;
    const FIXED_ALLOCATIONS: u64 = 16;
    const ALLOCATION_SLACK: u64 = 4096 + 16;
    let page = pg_sys::BLCKSZ as u64;
    let fragment_header = 2 * size_of::<pg_sys::OffsetNumber>() as u64;
    let max_delta = page + 2 * fragment_header;
    let capacity = crate::page::CAPACITY as u64;
    vec![
        ("GenericXLog states", GENERIC_XLOG_STATES * pg_sys::MAX_GENERIC_XLOG_PAGES as u64 * (page + max_delta)),
        ("the draft's writer", crate::cache::DRAFT_BUFFER as u64),
        ("the copy's buffer", bitbm25::COPY_CHUNK as u64),
        ("two pages", 2 * page),
        ("ExtendBufferedRelBy's buffer slots", u64::from(crate::page::alloc::EXTEND_STEP) * size_of::<pg_sys::Buffer>() as u64),
        ("HeldInterrupts", size_of::<crate::insert_merge::HeldInterrupts>() as u64),
        ("Attempt", size_of::<crate::insert_merge::Attempt>() as u64),
        ("the metapage's copies", META_COPIES * (size_of::<crate::page::meta::Meta>() as u64 + capacity * (1 + DECODED_FACTOR))),
        ("allocator overhead", FIXED_ALLOCATIONS * ALLOCATION_SLACK),
        ("the engine's small structs (MERGE_FIXED)", bitbm25::MERGE_FIXED),
        ("a pruning pass's batch", crate::view::PRUNE_BATCH_BYTES),
        ("the key columns' bounds kept", KEPT_BOUNDS_BYTES as u64),
        ("the remembered indexes", ((16 + 8 + REMEMBERED_INDEXES + 1) * size_of::<pg_sys::Oid>()) as u64),
    ]
}
/// Map probes per attempt, misses included (I20).
pub(crate) const INSERT_PROBE_LIMIT: usize = 256;
/// New mappings per attempt.
pub(crate) const INSERT_MAP_LIMIT: usize = 64;
/// `Merge::prepare` calls per attempt.
pub(crate) const INSERT_PREPARE_LIMIT: usize = 4;
/// A larger encoded manifest, at planning or at the swap's admission, defers the inserter's
/// merge whatever the budget (R14, I37).
pub(crate) const INSERT_MANIFEST_BYTES: u64 = 4 << 20;

/// The manifest bound in force: `INSERT_MANIFEST_BYTES`, or in test builds
/// `bitbm25.test_manifest_cap` (I20).
fn manifest_bound() -> u64 {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(b) = crate::mutations::manifest_cap() {
        return b;
    }
    INSERT_MANIFEST_BYTES
}

/// Bytes examined per attempt (checksums, and a run's term dictionaries read by the engine's
/// lower bound and its sizing pass): at most twice the cap.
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
/// - A2 (`K_PLAN`): what planning holds a segment entry at its peak, every collection reserved
///   at the entries' count (G1, G5): the larger of pruning's sets (`PRUNE_ENTRY_BYTES`, made and
///   freed before the rest) and the rest, which is through the attempt the entry's mapping slot,
///   its group member, its group and its barrier; then the larger of grouping's placement and a
///   run and its member with the larger of the candidates' phase (over one stretch its stats,
///   `merge_plan`'s copies and its plan grown by push, the run list, the bytes and the cap's
///   ranges grown by push) and the runs' (a candidate's rejection key, and over one run its
///   inputs thrice, its mapping and its parts twice);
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
pub(crate) const K_PLAN: u64 = {
    use std::mem::size_of;
    const fn max(a: usize, b: usize) -> usize {
        if a > b {
            a
        } else {
            b
        }
    }
    let member = size_of::<usize>();
    let held = size_of::<Option<Held>>() + member + size_of::<Vec<usize>>() + member;
    let grouping = size_of::<(Option<crate::descriptor::Group>, usize)>();
    let run = size_of::<Run>() + member;
    let stretch = size_of::<bitbm25::SegmentStats>()
        + 2 * size_of::<u64>()
        + 2 * size_of::<Vec<usize>>()
        + member
        + size_of::<Vec<usize>>()
        + member
        + size_of::<(Vec<usize>, Option<Reason>)>()
        + member
        + size_of::<u64>()
        + 2 * size_of::<std::ops::Range<usize>>();
    let runs = size_of::<Vec<(u64, u64)>>() + size_of::<(u64, u64)>() + 3 * size_of::<MergeInput>() + size_of::<Held>() + 2 * size_of::<bitbm25::Part>();
    ceil_div(max(PRUNE_ENTRY_BYTES as usize, held + max(grouping, run + max(stretch, runs))), crate::page::manifest::SEGMENT_BYTES)
};

/// What pruning's sets hold an entry (`cache::prune_slots`, before planning's collections are
/// made): `view::prune_slots_with`'s live chain ids (an entry's chain and its exclusion's), then
/// `Rejections::keep`'s chain ids, one set at a time, each made `with_capacity` its count, so at
/// most `table_bytes(2n, 8)` for n entries. That is at most n × `table_bytes(2, 8)` for every n:
/// below 15 ids the table has 16 buckets; from 15 up, under 32n/7 buckets of 9 bytes and 16 more,
/// under 42n + 16 bytes (`prune_term_bounds_sets` checks every n up to the largest manifest).
pub(crate) const PRUNE_ENTRY_BYTES: u64 = crate::view::table_bytes(2, std::mem::size_of::<u64>());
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
/// and the slot tables' growth to hold them (A3, Codex I2), and the manifest terms at `manifest_bytes` encoded (A1, A2, A4, A6), with A5's claim
/// runs and output page list at the cap; None on overflow. A run's estimate is
/// `PreparedMerge::estimate()` + this.
pub(crate) fn am_bytes(inputs_metadata: u64, new_mappings: u64, manifest_bytes: u64, cap: u64) -> Option<u64> {
    am_terms(inputs_metadata, new_mappings, manifest_bytes, cap)?.iter().try_fold(0u64, |sum, &(_, bytes)| sum.checked_add(bytes))
}

/// `am_bytes` by class, A1 to A6 (the `terms=` line, and the charge each class's site is held to):
/// A1 `K_READ` × E, A2 `K_PLAN` × E, A3 the metadata of the mappings and the growth of their slot
/// tables, A4 `K_CLAIM` × E, A5 12 B
/// per page of the output's cap, A6 `K_SWAP` × E and 12 B per page of the manifest.
pub(crate) fn am_terms(inputs_metadata: u64, new_mappings: u64, manifest_bytes: u64, cap: u64) -> Option<[(&'static str, u64); 6]> {
    let e = manifest_bytes;
    let pages = |b: u64| b.div_ceil(CAPACITY as u64);
    Some([
        ("A1", K_READ.checked_mul(e)?),
        ("A2", K_PLAN.checked_mul(e)?),
        ("A3", inputs_metadata.checked_add(new_mappings)?),
        ("A4", K_CLAIM.checked_mul(e)?),
        ("A5", pages(cap).checked_mul(12)?),
        ("A6", K_SWAP.checked_mul(e)?.checked_add(pages(e).checked_mul(12)?)?),
    ])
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
    /// A3: planning's cost and the slot tables' growth to take every slot the attempt may put
    /// (`view::Room`, Codex I2), with FIXED_BYTES, over the budget: refused before they grow.
    Slots { need: Option<u64>, budget: u64 },
    /// A3: planning's cost, the attempt's other mappings and the continuation's growth to remember
    /// a miss or a refusal (`Rejections::growth`), with FIXED_BYTES, over the budget: refused
    /// before it grows.
    Rejections { need: Option<u64>, budget: u64 },
    /// The cache's STAMP isn't this cluster's (`cache::stamp_matches`): the probe never builds and
    /// never wipes, so nothing is probed (RC-I3).
    Stamp,
}

pub(crate) fn planning(manifest_bytes: u64, budget: u64) -> Result<(), PlanningRefused> {
    if manifest_bytes > manifest_bound() {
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
    /// The run's `prepare_bound` (E13), from planning's own calculation (finding 5).
    bound: u64,
    inputs_metadata: u64,
    new_mappings: u64,
    inputs: Vec<MergeInput>,
}

impl Admission {
    /// `new_mappings`: the metadata of the attempt's other new mappings (not the run's inputs,
    /// which `inputs_metadata` counts whoever opened them), and the slot tables' growth.
    pub(crate) fn new(budget: u64, cap: u64, estimate: u64, inputs_metadata: u64, new_mappings: u64, inputs: Vec<MergeInput>) -> Admission {
        Admission { budget, cap, estimate, bound: 0, inputs_metadata, new_mappings, inputs }
    }

    /// The admission with the run's `prepare_bound`.
    pub(crate) fn with_bound(self, bound: u64) -> Admission {
        Admission { bound, ..self }
    }

    /// The engine's estimate (E1–E12) and its lower bound (E13).
    pub(crate) fn engine(&self) -> (u64, u64) {
        (self.estimate, self.bound)
    }

    /// The six AM terms at a manifest of `manifest_bytes` encoded bytes (None: overflow).
    pub(crate) fn am(&self, manifest_bytes: u64) -> Option<u64> {
        am_bytes(self.inputs_metadata, self.new_mappings, manifest_bytes, self.cap)
    }

    /// The six AM terms by class, A1 to A6, at a manifest of `manifest_bytes` encoded bytes (None:
    /// overflow): what the trace names and each class's site is held to (measure builds).
    #[cfg(feature = "measure")]
    pub(crate) fn terms(&self, manifest_bytes: u64) -> Option<[(&'static str, u64); 6]> {
        am_terms(self.inputs_metadata, self.new_mappings, manifest_bytes, self.cap)
    }

    /// The budget it was admitted under (the record, the trace).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
    pub(crate) fn budget(&self) -> u64 {
        self.budget
    }

    pub(crate) fn inputs(&self) -> &[MergeInput] {
        &self.inputs
    }

    /// The output's limit the run was admitted with (A5's term).
    pub(crate) fn cap(&self) -> u64 {
        self.cap
    }

    /// The check, at a manifest of `manifest_bytes` encoded bytes: Ok with the run's whole
    /// estimate (engine + AM, without FIXED_BYTES; the copy streams, so no output-sized buffer).
    pub(crate) fn check(&self, manifest_bytes: u64) -> Result<u64, Refused> {
        if manifest_bytes > manifest_bound() {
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
        RejectionKey { index, incarnation, inputs: Self::inputs_of(entries, run), schema }
    }

    /// A key's inputs: each member's chain id and its exclusion's (0: none).
    fn inputs_of(entries: &[SegmentEntry], run: &Run) -> Vec<(u64, u64)> {
        run.members.iter().map(|&i| Self::input(&entries[i])).collect()
    }

    /// A key's input for entry `e`.
    fn input(e: &SegmentEntry) -> (u64, u64) {
        (e.chain.chain_id, e.exclusion.map_or(0, |c| c.chain_id))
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

/// A miss or a refusal for the continuation to remember (`Examiner::remember`).
pub(crate) enum Remember {
    Miss { index: pg_sys::Oid, incarnation: u64, chain_id: u64 },
    Over { key: RejectionKey, estimate: u64, inputs_metadata: u64 },
}

/// The capacity a table of `len` entries with no room left is rebuilt at to take one more: twice
/// its entries, and 3 for an empty one (hashbrown's own growth doubles its buckets alike).
fn grown(len: usize) -> usize {
    (2 * len).max(3)
}

/// What making room for one more entry in a table of `len` entries in `capacity` allocates: a
/// table made `with_capacity(grown(len))` if it has no room left (`view::table_bytes`), else
/// nothing.
fn room_bytes(len: usize, capacity: usize, entry: usize) -> u64 {
    if len == capacity {
        crate::view::table_bytes(grown(len), entry)
    } else {
        0
    }
}

/// `t` rebuilt at `grown` if it has no room for one more entry (`room_bytes`): the new table made
/// `with_capacity`, the entries moved over, the old one freed after. An insert of a new key then
/// allocates nothing (hashbrown reserves before it looks a key up, so a key already held is
/// replaced through `get_mut`, never inserted).
fn make_room<K: Eq + std::hash::Hash, V>(t: &mut HashMap<K, V>) {
    if t.len() == t.capacity() {
        let mut new = HashMap::with_capacity(grown(t.len()));
        new.extend(t.drain());
        *t = new;
    }
}

/// `make_room` for a set.
fn make_set_room<K: Eq + std::hash::Hash>(t: &mut HashSet<K>) {
    if t.len() == t.capacity() {
        let mut new = HashSet::with_capacity(grown(t.len()));
        new.extend(t.drain());
        *t = new;
    }
}

impl Rejections {
    /// `index` planned now: the most recent; past the 8 most recent, the oldest one's rejections
    /// go (its planner mappings go too: `view::drop_planner_slots`, G4). The indexes remembered.
    pub(crate) fn planned(&mut self, index: pg_sys::Oid) -> &[pg_sys::Oid] {
        self.recent.retain(|&o| o != index);
        self.recent.push(index);
        if self.recent.len() > REMEMBERED_INDEXES {
            let gone = self.recent.remove(0);
            self.misses.retain(|k, _| k.0 != gone);
            self.over.retain(|k, _| k.index != gone);
        }
        &self.recent
    }

    /// What remembering `what` allocates, exactly as `remember` makes room (`room_bytes`): a new
    /// index's set and its slot in `misses`, room in a set for a new chain id, room in `over` for
    /// a new key, and nothing for what is already remembered (a refusal's value is replaced). A
    /// new key's inputs were allocated with it (A2's runs term).
    pub(crate) fn growth(&self, what: &Remember) -> u64 {
        use std::mem::size_of;
        match what {
            Remember::Miss { index, incarnation, chain_id } => match self.misses.get(&(*index, *incarnation)) {
                Some(set) if set.contains(chain_id) => 0,
                Some(set) => room_bytes(set.len(), set.capacity(), size_of::<u64>()),
                None => room_bytes(self.misses.len(), self.misses.capacity(), size_of::<((pg_sys::Oid, u64), HashSet<u64>)>()) + room_bytes(0, 0, size_of::<u64>()),
            },
            Remember::Over { key, .. } if self.over.contains_key(key) => 0,
            Remember::Over { .. } => room_bytes(self.over.len(), self.over.capacity(), size_of::<(RejectionKey, (u64, u64))>()),
        }
    }

    /// Remembers `what`, allocating what `growth` says.
    pub(crate) fn remember(&mut self, what: Remember) {
        match what {
            Remember::Miss { index, incarnation, chain_id } => self.miss(index, incarnation, chain_id),
            Remember::Over { key, estimate, inputs_metadata } => self.over(key, estimate, inputs_metadata),
        }
    }

    pub(crate) fn miss(&mut self, index: pg_sys::Oid, incarnation: u64, chain_id: u64) {
        let k = (index, incarnation);
        if !self.misses.contains_key(&k) {
            make_room(&mut self.misses);
            self.misses.insert(k, HashSet::new());
        }
        let set = self.misses.get_mut(&k).expect("a set made above");
        if !set.contains(&chain_id) {
            make_set_room(set);
            set.insert(chain_id);
        }
    }

    pub(crate) fn missed(&self, index: pg_sys::Oid, incarnation: u64, chain_id: u64) -> bool {
        self.misses.get(&(index, incarnation)).is_some_and(|m| m.contains(&chain_id))
    }

    /// The wrap: an attempt reached the end of its candidates.
    pub(crate) fn clear_misses(&mut self, index: pg_sys::Oid, incarnation: u64) {
        self.misses.remove(&(index, incarnation));
    }

    /// What `live` (the manifest at `incarnation`) no longer fixes goes from the misses (F5): a
    /// miss whose entry left it, and the misses of the index's other incarnations, in a pass
    /// `halt` can end at any miss (Codex M1). Refused runs are kept to the current candidates by
    /// `keep_runs`, which runs before any refusal is added in an attempt, so `over` holds at most
    /// the runs the current entries can form, however many flushes went by.
    pub(crate) fn keep(&mut self, index: pg_sys::Oid, incarnation: u64, live: &[SegmentEntry], halt: &mut impl crate::view::Halt) {
        self.misses.retain(|k, _| k.0 != index || k.1 == incarnation);
        let Some(m) = self.misses.get_mut(&(index, incarnation)) else { return };
        // made at its count, so it allocates `table_bytes(n, 8)` once (A2's pruning term)
        let mut chains = HashSet::with_capacity(live.len());
        chains.extend(live.iter().map(|e| e.chain.chain_id));
        crate::view::prune_set(m, halt, |id| !chains.contains(id), |_| {});
    }

    /// Keeps of `index`'s refused runs only those among the candidates now, at `incarnation` in
    /// `schema`, whose keys' inputs `runs` holds, sorted: a run no longer a candidate is never
    /// asked again until it is one, so `over` holds at most the candidates' count, however many
    /// flushes went by (F5).
    pub(crate) fn keep_runs(&mut self, index: pg_sys::Oid, incarnation: u64, schema: bitbm25::SchemaId, runs: &[Vec<(u64, u64)>]) {
        self.over.retain(|k, _| k.index != index || (k.incarnation == incarnation && k.schema == schema && runs.binary_search(&k.inputs).is_ok()));
    }

    pub(crate) fn over(&mut self, key: RejectionKey, estimate: u64, inputs_metadata: u64) {
        if let Some(v) = self.over.get_mut(&key) {
            *v = (estimate, inputs_metadata);
            return;
        }
        make_room(&mut self.over);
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

    /// Test builds: `misses` filled with keys of no index (each an empty set) until it holds at
    /// least `n` and has no room left; its length and capacity.
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn fill_misses(&mut self, n: usize) -> (usize, usize) {
        let mut k = 0u32;
        while self.misses.len() < n || self.misses.len() < self.misses.capacity() {
            self.misses.insert((pg_sys::Oid::from(u32::MAX - k), 0), HashSet::new());
            k += 1;
        }
        self.misses_table()
    }

    /// Test builds: what remembering `n` new refusals grows `over` by from its state now, each
    /// charged as `growth` charges it (a budget's allowance for an attempt's refusals).
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn over_growth(&self, n: usize) -> u64 {
        let (mut len, mut capacity, mut bytes) = (self.over.len(), self.over.capacity(), 0);
        for _ in 0..n {
            if len == capacity {
                bytes += room_bytes(len, capacity, std::mem::size_of::<(RejectionKey, (u64, u64))>());
                capacity = HashMap::<RejectionKey, (u64, u64)>::with_capacity(grown(len)).capacity();
            }
            len += 1;
        }
        bytes
    }

    /// Test builds: `misses`' length and capacity.
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn misses_table(&self) -> (usize, usize) {
        (self.misses.len(), self.misses.capacity())
    }
}

/// Tests (Task 10 fix 4): what remembering allocates at its peak, measured by the counting
/// allocator, beside `Rejections::growth`'s charge, from tables of at least `n` entries (`n` ≥ 1)
/// with no room left: a new index's miss, a new chain id's, a new refusal, and a miss and a
/// refusal already remembered (nothing). Each with whether the charge is exact (a table of 15
/// entries or more rebuilt, and no new set's beside it: `table_bytes` bounds small ones).
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
pub(crate) fn measured_rejections(n: usize) -> Vec<(&'static str, u64, u64, bool)> {
    fn measured(r: &mut Rejections, what: Remember) -> (u64, u64) {
        let charge = r.growth(&what);
        let scope = crate::measure::AttemptScope::open();
        r.remember(what);
        (scope.peak() as u64, charge)
    }
    /// `add` until the table `size` reads holds at least `n` and has no room left: the next k.
    fn fill(r: &mut Rejections, n: usize, add: impl Fn(&mut Rejections, u64), size: impl Fn(&Rejections) -> (usize, usize)) -> u64 {
        let mut k = 0;
        while size(r).0 < n || size(r).0 < size(r).1 {
            add(r, k);
            k += 1;
        }
        k
    }
    let oid = |k: u64| pg_sys::Oid::from(k as u32 + 1);
    let key = |k: u64| RejectionKey { index: oid(0), incarnation: 0, inputs: vec![(k, 0)], schema: bitbm25::SchemaId { base: 0, paths: 0 } };
    let exact = n >= 15;
    let mut out = Vec::new();
    let mut r = Rejections::default();
    let k = fill(&mut r, n, |r, k| r.miss(oid(k), 0, 1), |r| (r.misses.len(), r.misses.capacity()));
    let (m, c) = measured(&mut r, Remember::Miss { index: oid(k), incarnation: 0, chain_id: 1 });
    out.push(("a new index's miss", m, c, false));
    let (m, c) = measured(&mut r, Remember::Miss { index: oid(0), incarnation: 0, chain_id: 1 });
    out.push(("a miss remembered", m, c, true));
    let mut r = Rejections::default();
    let k = fill(&mut r, n, |r, k| r.miss(oid(0), 0, k), |r| r.misses.get(&(oid(0), 0)).map_or((0, 0), |s| (s.len(), s.capacity())));
    let (m, c) = measured(&mut r, Remember::Miss { index: oid(0), incarnation: 0, chain_id: k });
    out.push(("a new chain id's miss", m, c, exact));
    let mut r = Rejections::default();
    let k = fill(&mut r, n, |r, k| r.over(key(k), 1, 1), |r| (r.over.len(), r.over.capacity()));
    let (m, c) = measured(&mut r, Remember::Over { key: key(k), estimate: 1, inputs_metadata: 1 });
    out.push(("a new refusal", m, c, exact));
    let (m, c) = measured(&mut r, Remember::Over { key: key(0), estimate: 2, inputs_metadata: 2 });
    out.push(("a refusal remembered", m, c, true));
    out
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
    Runs { runs: Vec<Run>, admitted: Option<(usize, Admission)>, limit: Option<Limit> },
}

/// Planning's counts (RC-I8, finding 4), updated in place as each operation happens, failed ones
/// included, so an attempt that stops early, or an ERROR, still counts what planning did: files
/// probed and mapped, merges prepared, bytes examined, and each run left, by reason, when it was
/// left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlanStats {
    pub(crate) probes: u64,
    pub(crate) maps: u64,
    pub(crate) prepares: u64,
    pub(crate) examined: u64,
    pub(crate) left: [u64; 8],
    /// Test builds: what `test_last_merge` shows of planning.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pub(crate) record: PlanRecord,
}

/// Test builds: planning's observations for `test_last_merge` (RC-I14, I8, finding 5), each taken
/// where it happens: the manifest pages walked, the chain ids probed and checksummed in order, the
/// runs prepared, the limit reached and the charge it refused, and the last admission refusal
/// with its need (the run's remembered value or estimate, with its AM terms and FIXED_BYTES).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlanRecord {
    pub(crate) walked_pages: u64,
    pub(crate) probed: Vec<u64>,
    pub(crate) checksummed: Vec<u64>,
    pub(crate) prepared: Vec<Vec<u64>>,
    pub(crate) limit: Option<Limit>,
    pub(crate) limit_charge: u64,
    pub(crate) refusal: &'static str,
    pub(crate) need: Option<u64>,
}

impl PlanStats {
    /// A run left for `why`.
    pub(crate) fn left(&mut self, why: Reason) {
        self.left[why as usize] += 1;
    }

    /// The runs left for `why` so far.
    pub(crate) fn left_for(&self, why: Reason) -> u64 {
        self.left[why as usize]
    }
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

/// R31's whole-file checksum of `seg` against `e` (test builds count it for `test_stop_after`).
fn checksum(seg: &bitbm25::Segment, e: &SegmentEntry, stop: &dyn Fn() -> bool) -> Option<bool> {
    let r = crate::cache::checksum_matches(seg, e, crate::cache::Scope::File, stop);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if r.is_some() {
        crate::mutations::op_done(crate::mutations::Op::Checksum);
    }
    r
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
    stats: &'a mut PlanStats,
    /// The metadata of the mappings this attempt opened and holds, from the growth of the slot
    /// tables that hold them, and the continuation's growth (A3).
    held_new: u64,
    /// Each entry's verified mapping once examined, a slot an entry (A2: reserved exactly).
    seen: Vec<Option<Held>>,
    /// Units of work polled so far: the stop is asked once every 64, across grouping, the
    /// candidates, their keys and the runs (F11, G7).
    polls: u32,
}

impl<'a> Examiner<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(index: &'a PgRelation, incarnation: u64, budget: u64, planning: u64, slots: u64, cap: u64, stop: fn() -> bool, entries: usize, stats: &'a mut PlanStats) -> Examiner<'a> {
        Examiner { index, incarnation, budget, planning, cap, stop, stats, held_new: slots, seen: (0..entries).map(|_| None).collect(), polls: 0 }
    }

    /// A unit of planning's work polled: true once the stop, asked every 64th, says stop.
    fn tick(&mut self) -> bool {
        self.polls = self.polls.wrapping_add(1);
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        if self.polls % 64 == 0 {
            crate::mutations::at("tick");
        }
        self.polls % 64 == 0 && (self.stop)()
    }

    /// A3's other mappings for a run of `members`: the metadata of the mappings this attempt
    /// opened that aren't the run's own (its inputs' count in its own term, whoever opened them),
    /// and the slot tables' growth. One count for a remembered refusal and a fresh decision alike
    /// (G3).
    fn others(&self, members: &[usize]) -> u64 {
        let own = members.iter().filter_map(|&i| self.seen[i].as_ref()).filter(|h| h.new).map(|h| h.metadata).fold(0u64, u64::saturating_add);
        self.held_new.saturating_sub(own)
    }
    /// A3, the slot tables' rule for the continuation (Codex I2): `what` remembered, the growth
    /// of REJECTIONS' tables it makes (`Rejections::growth`) admitted with planning's cost and
    /// the attempt's other mappings before it is allocated, then held with them (`others`).
    fn remember(&mut self, what: Remember) -> Result<(), PlanningRefused> {
        let growth = REJECTIONS.with(|r| r.borrow().growth(&what));
        if growth > 0 {
            let need = self.planning.checked_add(self.held_new).and_then(|n| n.checked_add(growth));
            if !need.is_some_and(|n| admits(n, self.budget)) {
                return Err(PlanningRefused::Rejections { need: need.and_then(|n| n.checked_add(FIXED_BYTES)), budget: self.budget });
            }
            self.held_new = self.held_new.saturating_add(growth);
        }
        let _site = am_site!(A3);
        REJECTIONS.with(|r| r.borrow_mut().remember(what));
        Ok(())
    }

    /// `bytes` more examined (checksums and sizing reads), within twice the cap.
    fn charge(&mut self, bytes: u64) -> Result<(), Halt> {
        match self.stats.examined.checked_add(bytes) {
            Some(n) if n <= examine_budget(self.cap) => {
                self.stats.examined = n;
                Ok(())
            }
            _ => Err(self.limit(Limit::Examined, bytes)),
        }
    }

    /// A limit reached, and (test builds) the charge it refused.
    fn limit(&mut self, l: Limit, _charge: u64) -> Halt {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            self.stats.record.limit = Some(l);
            self.stats.record.limit_charge = _charge;
        }
        Halt::Limit(l)
    }

    /// Test builds: a checksum of chain `chain_id` begins.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    fn checksumming(&mut self, chain_id: u64) {
        crate::mutations::at("checksum");
        self.stats.record.checksummed.push(chain_id);
    }

    /// Test builds: an admission refusal: its kind (the last one's), and the first over-budget
    /// refusal's need (the newest run's: planning walks newest first).
    fn refused(&mut self, _r: &Refused) {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            let (kind, need) = match *_r {
                Refused::ManifestTooLarge { .. } => ("manifest-too-large", None),
                Refused::OverBudget { need } => ("over-budget", need.and_then(|n| n.checked_add(FIXED_BYTES))),
            };
            let rec = &mut self.stats.record;
            rec.refusal = kind;
            if rec.need.is_none() {
                rec.need = need;
            }
        }
    }

    /// Entry `i`'s verified mapping (R31): this attempt's own, the backend's slot (checksummed
    /// first if a query mapped it), or the file mapped, its header admitted from its bytes before
    /// anything is built from them (A3), then checksummed. A checksum the stop cut short is never
    /// taken for verified.
    fn examine(&mut self, entries: &[SegmentEntry], i: usize) -> Result<Examined, Halt> {
        if let Some(h) = &self.seen[i] {
            return Ok(Examined::Ready(h.clone()));
        }
        let e = &entries[i];
        let stop = self.stop;
        if let Some((seg, verified, token)) = crate::view::slot_segment(self.index, self.incarnation, e.chain.chain_id) {
            if !verified {
                // (a query's mapping, of the entry's length: `cache::ensure_built` keeps no other)
                self.charge(e.chain.bytes)?;
                #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                self.checksumming(e.chain.chain_id);
                match checksum(&seg, e, &stop) {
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
            self.seen[i] = Some(h.clone());
            return Ok(Examined::Ready(h));
        }
        if self.stats.probes >= INSERT_PROBE_LIMIT as u64 {
            return Err(self.limit(Limit::Probes, 0));
        }
        if self.stats.maps >= INSERT_MAP_LIMIT as u64 {
            return Err(self.limit(Limit::Maps, 0));
        }
        if self.stats.examined.checked_add(e.chain.bytes).is_none_or(|n| n > examine_budget(self.cap)) {
            return Err(self.limit(Limit::Examined, e.chain.bytes));
        }
        // the stop before each open and mapping (I2)
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::at("probe");
        if (self.stop)() {
            return Err(Halt::Stopped);
        }
        self.stats.probes += 1;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        self.stats.record.probed.push(e.chain.chain_id);
        let mapped = crate::cache::map_raw(self.index, self.incarnation, e);
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::op_done(crate::mutations::Op::Probe);
        let Some((bytes, file)) = mapped else { return Ok(Examined::Missing) };
        // every file mapped counts toward the limit, whatever its checks find next (Codex M2)
        self.stats.maps += 1;
        // a file of another length is no copy of this segment: refused before its header is
        // parsed or a byte checksummed, so the examination charged at the manifest's length is
        // the most it reads (finding 21)
        if (*bytes).as_ref().len() as u64 != e.chain.bytes {
            drop(bytes);
            crate::cache::remove_damaged(self.index, self.incarnation, e);
            return Ok(Examined::Damaged);
        }
        let Ok(metadata) = bitbm25::Segment::metadata_bytes((*bytes).as_ref()) else { return Ok(Examined::Missing) };
        let need = self.planning.checked_add(self.held_new).and_then(|n| n.checked_add(metadata));
        if !need.is_some_and(|n| admits(n, self.budget)) {
            return Err(Halt::Deferred(PlanningRefused::Header { chain_id: e.chain.chain_id, need: need.and_then(|n| n.checked_add(FIXED_BYTES)), budget: self.budget }));
        }
        let built = {
            let _site = am_site!(A3);
            bitbm25::Segment::from_bytes(bytes)
        };
        let Ok(seg) = built else { return Ok(Examined::Missing) };
        self.charge(e.chain.bytes)?;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        self.checksumming(e.chain.chain_id);
        match checksum(&seg, e, &stop) {
            None => Err(Halt::Stopped),
            Some(false) => {
                drop(seg);
                crate::cache::remove_damaged(self.index, self.incarnation, e);
                Ok(Examined::Damaged)
            }
            Some(true) => {
                {
                    let _site = am_site!(A3);
                    crate::view::put_verified(self.index, self.incarnation, e, seg.clone(), file);
                }
                self.held_new = self.held_new.saturating_add(metadata);
                let h = Held { seg, metadata, new: true };
                self.seen[i] = Some(h.clone());
                Ok(Examined::Ready(h))
            }
        }
    }

    /// The merge groups (R19, F3): without `partition_by` one group, the entries with a
    /// remembered miss its barriers; with it, each entry's group from its verified mapping's key
    /// bounds (newest first, within the limits), as VACUUM's `merge_groups` does. An entry whose
    /// bounds aren't known (a miss, a damaged file, or past a limit) is a barrier, kept once for
    /// all groups (G1), so no run crosses it. An entry past what the attempt may still examine is
    /// remembered as a miss, so the next attempt passes it by, and the entries before it are still
    /// grouped (G2); past the probes or the maps, every older entry is a barrier. Either is a limit
    /// reached, returned with the groups, so an attempt that admits no run is deferred and keeps
    /// its misses (F5, H2). A segment whose bounds tell no group stands alone. Every collection is
    /// reserved at the entries' count (A2).
    fn groups(&mut self, entries: &[SegmentEntry], desc: &Descriptor, oid: pg_sys::Oid) -> Result<(Groups, Option<Limit>), Halt> {
        let incarnation = self.incarnation;
        let missed = |i: usize| REJECTIONS.with(|r| r.borrow().missed(oid, incarnation, entries[i].chain.chain_id));
        let n = entries.len();
        let mut barriers = Vec::with_capacity(n);
        let Some(ranges) = &desc.ranges else {
            let mut members = Vec::with_capacity(n);
            for i in 0..n {
                work();
                if self.tick() {
                    return Err(Halt::Stopped);
                }
                match missed(i) {
                    true => barriers.push(i),
                    false => members.push(i),
                }
            }
            return Ok((Groups { members: vec![members], barriers }, None));
        };
        let cols = desc.key_columns();
        // each examined entry with its group (None: its bounds tell none, so it stands alone)
        let mut placed: Vec<(Option<crate::descriptor::Group>, usize)> = Vec::with_capacity(n);
        let mut limit = None;
        let mut keep = KEPT_BOUNDS_BYTES;
        for i in (0..n).rev() {
            work();
            if self.tick() {
                return Err(Halt::Stopped);
            }
            if matches!(limit, Some(Limit::Probes | Limit::Maps)) || missed(i) {
                barriers.push(i);
                continue;
            }
            // past the cap, never an input: its bounds only from a slot already verified, else a
            // barrier with no probe, and no miss, so a verified mapping made later serves (RC-I4)
            if entries[i].chain.bytes > self.cap && !crate::view::slot_segment(self.index, incarnation, entries[i].chain.chain_id).is_some_and(|(_, verified, _)| verified) {
                barriers.push(i);
                continue;
            }
            match self.examine(entries, i) {
                Ok(Examined::Ready(h)) => {
                    let mut bounds = Vec::with_capacity(cols.len());
                    for &c in &cols {
                        match h.seg.column_bounds_with(c as u16, &mut keep, &self.stop) {
                            Ok(b) => bounds.push(b),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Err(Halt::Stopped),
                            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
                        }
                    }
                    placed.push((ranges.group_in_place(&bounds), i));
                }
                Ok(Examined::Missing | Examined::Damaged) => {
                    self.remember(Remember::Miss { index: oid, incarnation, chain_id: entries[i].chain.chain_id }).map_err(Halt::Deferred)?;
                    barriers.push(i);
                }
                Err(Halt::Limit(Limit::Examined)) => {
                    limit.get_or_insert(Limit::Examined);
                    self.remember(Remember::Miss { index: oid, incarnation, chain_id: entries[i].chain.chain_id }).map_err(Halt::Deferred)?;
                    barriers.push(i);
                }
                Err(Halt::Limit(l)) => {
                    limit = Some(l);
                    barriers.push(i);
                }
                Err(h) => return Err(h),
            }
        }
        // walked newest first
        barriers.reverse();
        // the groups in key order, then each entry alone, each group's members reserved exactly
        placed.sort_unstable_by_key(|&(g, i)| (g.is_none(), g, i));
        let same = |a: &(Option<crate::descriptor::Group>, usize), b: &(Option<crate::descriptor::Group>, usize)| a.0.is_some() && a.0 == b.0;
        let mut members = Vec::with_capacity(placed.chunk_by(same).count());
        members.extend(placed.chunk_by(same).map(|c| c.iter().map(|&(_, i)| i).collect::<Vec<usize>>()));
        Ok((Groups { members, barriers }, limit))
    }
}

/// Entries a pruning pass visits between two asks of the stop (finding 2): an ask is a few
/// volatile reads, beside a thousand HashMap visits, each of which may unmap a file.
const PRUNE_STRIDE: u64 = 1024;

/// The inserter's pruning stop: `stop` asked once every PRUNE_STRIDE entries visited, and kept
/// once it says stop (the pass ends there, and no other begins). Every visit counts, the one at
/// which it heard the stop too (Codex M1).
struct PruneStop {
    stop: fn() -> bool,
    visited: u64,
    stopped: bool,
}

impl crate::view::Halt for PruneStop {
    fn stopped(&self) -> bool {
        self.stopped
    }
    fn halted(&mut self) -> bool {
        if !self.stopped && self.visited > 0 && self.visited.is_multiple_of(PRUNE_STRIDE) {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::at("pruning");
            self.stopped = (self.stop)();
        }
        self.visited += 1;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::op_done(crate::mutations::Op::Prune);
        self.stopped
    }
}

/// Plans an inserter's merge of `index` at `meta` under `budget`, `stop` polled throughout (Task
/// 10 passes its held region's pending check):
/// 1. planning's own cost at the encoded manifest's size is admitted before it is decoded (A1,
///    A2; I39), then the manifest is read;
/// 2. the backend's slots and rejections drop what no current entry holds (`cache::prune_slots`);
/// 3. the merge groups (F3) and `candidates` under the insert cap (F4), and the candidates'
///    rejection keys, which keep only their remembered refusals;
/// 4. newest first: a run whose remembered refusal still refuses at this attempt's terms is left
///    before anything is opened (F5); then each input's verified mapping (`Examiner::examine`:
///    A3's header admission, R31's checksum), the read of its term dictionaries charged (the
///    engine's lower bound and the sizing pass read them: G6), the lower bound, and `prepare`,
///    each admitted (R14); a refusal for budget is remembered.
///
/// The stop is asked once every 64 units of work throughout (`Examiner::tick`). The first run
/// admitted is returned with its owned `Admission` (I37) and prepared merge. A limit reached
/// with none admitted is `Planned::Runs { limit: Some(..) }` (deferred); every candidate looked
/// at with none admitted (the wrap) clears the misses.
pub(crate) fn plan(index: &PgRelation, desc: &Arc<Descriptor>, meta: &crate::page::meta::Meta, budget: u64, stop: fn() -> bool, stats: &mut PlanStats, pruned: &mut dyn FnMut(usize)) -> (Planned, Option<Prepared>) {
    // `map_raw` checks no stamp: asked once, read-only, before the first probe (R19, RC-I3)
    if !crate::cache::stamp_matches(crate::cache::StampAt::Plan) {
        return (Planned::Deferred(PlanningRefused::Stamp), None);
    }
    let manifest_bytes = meta.manifest.bytes;
    if let Err(r) = planning(manifest_bytes, budget) {
        return (Planned::Deferred(r), None);
    }
    crate::inject::injection_point(c"bitbm25-insert-merge-planning");
    let m = {
        let _site = am_site!(A1);
        crate::page::manifest::read_manifest_with(index, meta, stop)
    };
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        stats.record.walked_pages = crate::mutations::ops_done(crate::mutations::Op::Page);
    }
    let Some(m) = m else { return (Planned::Interrupted, None) };
    let entries = m.segments;
    plan_entries(index, desc, meta.incarnation, &entries, manifest_bytes, budget, stop, stats, pruned)
}

/// `plan` from its second step, over `entries`, the manifest at `incarnation` decoded from
/// `manifest_bytes` encoded bytes (tests: entries of their own making, planning's charge at
/// that size).
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_entries(index: &PgRelation, desc: &Arc<Descriptor>, incarnation: u64, entries: &[SegmentEntry], manifest_bytes: u64, budget: u64, stop: fn() -> bool, stats: &mut PlanStats, pruned: &mut dyn FnMut(usize)) -> (Planned, Option<Prepared>) {
    let o = crate::options::from_relation(index);
    let cap = insert_cap(crate::options::flush_bytes(index), o.max_merged_segment_kb);
    let target = match (&desc.ranges, o.target_segment_count) {
        (None, Some(t)) => t as usize,
        _ => 0,
    };
    let oid = index.oid();
    let schema = desc.id();
    // the index planned least recently past the 8 kept: its rejections go, and its planner
    // mappings with them (G4)
    #[cfg(feature = "measure")]
    let before = crate::measure::live_heap();
    let mut prune = PruneStop { stop, visited: 0, stopped: false };
    let remembered = REJECTIONS.with(|r| r.borrow_mut().planned(oid).to_vec());
    // C18: what the manifest no longer holds goes from the slots and the misses
    if !crate::view::drop_planner_slots(&remembered, &mut prune) {
        crate::cache::prune_slots(index, entries, &mut prune);
    }
    // RC-I11: what pruning freed of what was live before the attempt (measure builds read the heap
    // before and after both; others pass 0): the attempt's scope lowers its base by it
    #[cfg(feature = "measure")]
    pruned(before.saturating_sub(crate::measure::live_heap()));
    #[cfg(not(feature = "measure"))]
    pruned(0);
    // pruning visits every slot this backend holds, of any index: the stop every PRUNE_STRIDE
    // entries inside, each pass ending at the visit it hears it (Codex M1), and once right after
    // (I2)
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("pruned");
    if prune.stopped || stop() {
        return (Planned::Interrupted, None);
    }
    // A3: the slot tables made to take every slot the attempt may put, admitted before they grow,
    // so no put of the attempt replaces a table (Codex I2)
    let room = crate::view::Room::of(oid, INSERT_MAP_LIMIT);
    let slots = room.bytes();
    let floor = (K_READ + K_PLAN).checked_mul(manifest_bytes).and_then(|p| p.checked_add(slots));
    if !floor.is_some_and(|f| admits(f, budget)) {
        return (Planned::Deferred(PlanningRefused::Slots { need: floor.and_then(|f| f.checked_add(FIXED_BYTES)), budget }), None);
    }
    {
        let _site = am_site!(A3);
        room.make(oid);
    }
    let collections = am_site!(A2);
    let mut ex = Examiner::new(index, incarnation, budget, (K_READ + K_PLAN).saturating_mul(manifest_bytes), slots, cap, stop, entries.len(), stats);
    let (groups, mut limit) = match ex.groups(entries, desc, oid) {
        Ok(g) => g,
        Err(Halt::Deferred(r)) => return (Planned::Deferred(r), None),
        Err(Halt::Stopped) => return (Planned::Interrupted, None),
        Err(Halt::Limit(_)) => unreachable!("grouping records its limit"),
    };
    let Some(mut runs) = candidates(entries, &groups, Some(cap), o.dead_percent_threshold, target, Who::Inserter, || ex.tick()) else { return (Planned::Interrupted, None) };
    drop(groups);
    // the static rejections, counted as soon as they are known (finding 4)
    for r in &runs {
        if let Some(why) = r.rejected {
            ex.stats.left(why);
        }
    }
    // the candidates' keys' inputs, sorted, reserved exactly (A2), each walked a member at a time
    // between polls (R7: a tick every 64 members, Codex M1)
    let mut keys: Vec<Vec<(u64, u64)>> = Vec::with_capacity(runs.iter().filter(|r| r.rejected.is_none()).count());
    for r in runs.iter().filter(|r| r.rejected.is_none()) {
        let mut inputs = Vec::with_capacity(r.members.len());
        for &i in &r.members {
            work();
            if ex.tick() {
                return (Planned::Interrupted, None);
            }
            inputs.push(RejectionKey::input(&entries[i]));
        }
        keys.push(inputs);
    }
    keys.sort_unstable();
    REJECTIONS.with(|r| r.borrow_mut().keep_runs(oid, incarnation, schema, &keys));
    drop(keys);
    drop(collections);
    'runs: for k in 0..runs.len() {
        work();
        if ex.tick() {
            return (Planned::Interrupted, None);
        }
        // (a limit reached stops nothing here: `examine` and `charge` refuse what is past it, and
        // a run whose inputs are known is still asked: G2)
        if runs[k].rejected.is_some() {
            continue;
        }
        let run = runs[k].clone();
        let key = RejectionKey::of(oid, incarnation, entries, &run, schema);
        let inputs: Vec<MergeInput> = run.members.iter().map(|&i| MergeInput::of(&entries[i])).collect();
        // a remembered refusal, asked again with this attempt's terms before anything is opened
        if let Some((estimate, metadata)) = REJECTIONS.with(|r| r.borrow().remembered(&key)) {
            if let Err(r) = Admission::new(budget, cap, estimate, metadata, ex.others(&run.members), inputs.clone()).check(manifest_bytes) {
                ex.refused(&r);
                runs[k].rejected = Some(Reason::OverBudget);
                ex.stats.left(Reason::OverBudget);
                continue;
            }
        }
        let mut held = Vec::with_capacity(run.members.len());
        for &i in &run.members {
            match ex.examine(entries, i) {
                Ok(Examined::Ready(h)) => held.push(h),
                Ok(miss) => {
                    if let Err(r) = ex.remember(Remember::Miss { index: oid, incarnation, chain_id: entries[i].chain.chain_id }) {
                        return (Planned::Deferred(r), None);
                    }
                    let why = if matches!(miss, Examined::Damaged) { Reason::Damaged } else { Reason::NotCached };
                    runs[k].rejected = Some(why);
                    ex.stats.left(why);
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
        let others = ex.others(&run.members);
        let admission = |estimate: u64| Admission::new(budget, cap, estimate, metadata, others, inputs.clone());
        let parts: Vec<bitbm25::Part> = held.iter().map(|h| bitbm25::Part::new(h.seg.clone(), None)).collect();
        let merge = || bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(desc), parts.clone()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        // the lower bound scans the inputs' term dictionaries and the sizing pass reads them:
        // charged at their bytes before either (G6)
        if let Err(Halt::Limit(l)) = ex.charge(run.bytes) {
            limit = Some(l);
            continue;
        }
        let bound = merge().prepare_bound().unwrap_or(u64::MAX);
        if let Err(r) = admission(bound).check(manifest_bytes) {
            ex.refused(&r);
            if let Err(r) = ex.remember(Remember::Over { key, estimate: bound, inputs_metadata: metadata }) {
                return (Planned::Deferred(r), None);
            }
            runs[k].rejected = Some(Reason::OverBudget);
            ex.stats.left(Reason::OverBudget);
            continue;
        }
        if ex.stats.prepares == INSERT_PREPARE_LIMIT as u64 {
            // through `limit`, which records it for the tests (the other limits come that way)
            let Halt::Limit(l) = ex.limit(Limit::Prepares, 0) else { unreachable!("`limit` is a limit") };
            limit = Some(l);
            continue;
        }
        ex.stats.prepares += 1;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            ex.stats.record.prepared.push(inputs.iter().map(|i| i.chain_id).collect());
            crate::mutations::at("prepare");
        }
        let scratch = crate::build::scratch_dir(
            // SAFETY: the index's catalog row.
            unsafe { (*(*index.as_ptr()).rd_rel).reltablespace },
        );
        let prepared = match merge().scratch(&scratch.0).interrupt(stop).prepare() {
            Ok(p) => {
                #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                crate::mutations::op_done(crate::mutations::Op::Prepare);
                p
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return (Planned::Interrupted, None),
            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        };
        let estimate = prepared.estimate().unwrap_or(u64::MAX);
        let a = admission(estimate).with_bound(bound);
        if let Err(r) = a.check(manifest_bytes) {
            ex.refused(&r);
            if let Err(r) = ex.remember(Remember::Over { key, estimate, inputs_metadata: metadata }) {
                return (Planned::Deferred(r), None);
            }
            runs[k].rejected = Some(Reason::OverBudget);
            ex.stats.left(Reason::OverBudget);
            continue;
        }
        REJECTIONS.with(|r| r.borrow_mut().forget(&key));
        return (Planned::Runs { runs, admitted: Some((k, a)), limit: None }, Some(Prepared { merge: prepared, scratch }));
    }
    if limit.is_none() {
        // the wrap: every candidate looked at, so the misses are asked again next time
        REJECTIONS.with(|r| r.borrow_mut().clear_misses(oid, incarnation));
    }
    (Planned::Runs { runs, admitted: None, limit }, None)
}

// ---- outcomes, and the test builds' run of named inputs ----

/// How an inserter's merge attempt ended (`backend_merges` counts each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Merged,
    /// No run admitted, every candidate looked at.
    NoRun,
    /// Planning, a header, a limit, or a check before the swap deferred the merge (I37, I39).
    DeferredPlanning,
    /// Another backend held the merge lock.
    SkippedBusy,
    /// The output passed the cap (`merge-scratch-limit`): nothing written.
    OutputOverCap,
    /// A cancel or timeout was pending: the attempt left its merge, and the statement then ends
    /// with that error.
    Interrupted,
    /// Publication gave up polling for the structure lock (`INSERT_PUBLISH_POLLS`).
    PublishBusy,
    /// The swap refused it: an input or its exclusion changed (R8).
    Refused,
    /// An ERROR ended the attempt (and its statement).
    Errored,
}

impl Outcome {
    /// Its name as the counters and the tests spell it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Outcome::Merged => "merged",
            Outcome::NoRun => "no_run",
            Outcome::DeferredPlanning => "deferred_planning",
            Outcome::SkippedBusy => "skipped_busy",
            Outcome::OutputOverCap => "output_over_cap",
            Outcome::Interrupted => "interrupted",
            Outcome::PublishBusy => "publish_busy",
            Outcome::Refused => "refused",
            Outcome::Errored => "errored",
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
/// refusal id) is `OutputOverCap`; the engine's stop (its `interrupted` refusal) is `Interrupted`;
/// anything else (a full disk, an allocation refused, a batch past its bound) is raised by kind
/// (F12, RC-I16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssembleFailure {
    OverCap,
    Interrupted,
    Raise,
}

pub(crate) fn assemble_failure(e: &std::io::Error) -> AssembleFailure {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) if *id == "merge-scratch-limit" => AssembleFailure::OverCap,
        Some(bitbm25::Diagnostic::Refused { id, .. }) if *id == "interrupted" => AssembleFailure::Interrupted,
        _ => AssembleFailure::Raise,
    }
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run by `insert_merge::merge_run` after its output is finished, before it takes the
    /// structure lock (a manifest grown in between).
    pub(crate) static BEFORE_SWAP: std::cell::Cell<Option<fn(&PgRelation)>> = const { std::cell::Cell::new(None) };
}

/// What `run_inputs` reports (`test_merge_run`'s columns).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) outcome: Outcome,
    pub(crate) taken: Taken,
    /// The run's whole estimate (engine + AM), admitted or refused at.
    pub(crate) estimate: u64,
    /// The attempt scope's peak above its base (C17).
    pub(crate) heap_peak: u64,
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests (a negative control, Sonnet I2): `run_inputs` admits its run without this term of
    /// its estimate: an engine class by its name (`estimate_terms`), "engine" (the engine's whole
    /// estimate) or "A3" (the inputs' metadata).
    pub(crate) static DROP_TERM: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// The engine's estimate and the inputs' metadata without `DROP_TERM`'s term (tests).
#[cfg(any(test, feature = "pg_test"))]
fn without_dropped(p: &bitbm25::PreparedMerge, engine: u64, metadata: u64) -> (u64, u64) {
    match DROP_TERM.with(|d| d.get()) {
        None => (engine, metadata),
        Some("A3") => (engine, 0),
        Some("engine") => (0, metadata),
        Some(name) => {
            let term = p.estimate_terms().into_iter().find(|t| t.0 == name).unwrap_or_else(|| panic!("no engine term {name}")).1;
            (engine - term, metadata)
        }
    }
}

/// The entries of `chain_ids`, by manifest position.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
fn positions_of(entries: &[SegmentEntry], chain_ids: &[u64]) -> Vec<usize> {
    chain_ids.iter().map(|id| entries.iter().position(|e| e.chain.chain_id == *id).unwrap_or_else(|| panic!("no segment of chain {id}"))).collect()
}

/// Verified mappings of the entries at `members`, through `ex` (the test helpers): `Err` with
/// the need A3's header admission refused one at; an error, not a panic, past the attempt's
/// limits (64 new mappings: Codex M3) or for a file it can't verify.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
fn held_members(ex: &mut Examiner, entries: &[SegmentEntry], members: &[usize], who: &str) -> Result<Vec<Held>, Option<u64>> {
    let mut held = Vec::with_capacity(members.len());
    for &i in members {
        match ex.examine(entries, i) {
            Ok(Examined::Ready(h)) => held.push(h),
            Ok(_) => pgrx::error!("{who}: segment {} has no verified cache file", entries[i].chain.chain_id),
            Err(Halt::Limit(Limit::Maps)) => pgrx::error!("{who}: its inputs need more than the {INSERT_MAP_LIMIT} new mappings an attempt may open"),
            Err(Halt::Limit(l)) => pgrx::error!("{who}: its inputs pass the attempt's {l:?} limit"),
            Err(Halt::Deferred(PlanningRefused::Header { need, .. })) => return Err(need),
            Err(Halt::Deferred(r)) => unreachable!("examining refuses only a header: {r:?}"),
            Err(Halt::Stopped) => crate::diag::raise_engine(std::io::Error::from(std::io::ErrorKind::Interrupted), crate::diag::EngineAt::Other),
        }
    }
    Ok(held)
}

/// Verified mappings of the entries at `members` and their prepared merge (M12): the engine's
/// estimate and the AM terms at `cap` (the inputs' metadata included), nothing admitted,
/// assembled, claimed or published.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
fn prepare_members(index: &PgRelation, desc: &Arc<Descriptor>, meta: &crate::page::meta::Meta, entries: &[SegmentEntry], members: &[usize], cap: u64) -> (Prepared, u64, u64) {
    let mut stats = PlanStats::default();
    let mut ex = Examiner::new(index, meta.incarnation, u64::MAX, 0, 0, u64::MAX / 4, crate::diag::engine_interrupt, entries.len(), &mut stats);
    let held = held_members(&mut ex, entries, members, "test_prepare_run").unwrap_or_else(|_| unreachable!("no header refused under an unbounded budget"));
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

/// The engine's lower bound (E13, `prepare_bound`) of the run of `chain_ids` and the inputs'
/// metadata (A3: `Segment::metadata_bytes` of each cache file, as a cold attempt admits it): what
/// planning asks first of a run, before anything is prepared (tests: what a refusal at the bound
/// remembers).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn bound_of(index: &PgRelation, chain_ids: &[u64]) -> (u64, u64) {
    let meta = crate::page::meta::read_meta(index);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let entries = crate::page::manifest::read_manifest(index, &meta).segments;
    let mut stats = PlanStats::default();
    let mut ex = Examiner::new(index, meta.incarnation, u64::MAX, 0, 0, u64::MAX / 4, crate::diag::engine_interrupt, entries.len(), &mut stats);
    let members = positions_of(&entries, chain_ids);
    let held = held_members(&mut ex, &entries, &members, "bound_of").unwrap_or_else(|_| unreachable!("no header refused under an unbounded budget"));
    let metadata = members.iter().map(|&i| bitbm25::Segment::metadata_bytes(&std::fs::read(crate::cache::segment_path(index, meta.incarnation, &entries[i])).expect("the cache file reads")).expect("a header")).sum::<u64>();
    let parts: Vec<bitbm25::Part> = held.iter().map(|h| bitbm25::Part::new(h.seg.clone(), None)).collect();
    let merge = bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(&desc), parts).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    (merge.prepare_bound().unwrap_or(u64::MAX), metadata)
}

/// `test_merge_run`: the run of `chain_ids`, from verified mappings, admitted under `budget` with
/// `output_limit` as its cap and merged by `merge_run`, admitted as planning admits (Codex N6):
/// planning's own cost before the manifest is read, each input's header before it is mapped
/// (A3), the engine's lower bound before `prepare`, then its estimate; a refusal at any is
/// `NoRun` (its estimate the need refused), nothing taken. An input with an exclusion is refused
/// with an error (the inserter merges none: its rows would be published again, Codex N5), unless
/// `stale_exclusions`, where its inputs name exclusions that aren't theirs, so the swap refuses it
/// (R8). The attempt scope opens first (C17).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn run_inputs(index: &PgRelation, chain_ids: &[u64], stale_exclusions: bool, budget: u64, output_limit: u64, guard: &MergeGuard) -> Report {
    let scope = crate::measure::AttemptScope::open();
    let refused = |need: Option<u64>| Report { outcome: Outcome::NoRun, taken: Taken::default(), estimate: need.unwrap_or(u64::MAX), heap_peak: scope.peak() as u64 };
    let meta = crate::page::meta::read_meta(index);
    let e = meta.manifest.bytes;
    match planning(e, budget) {
        Ok(()) => {}
        Err(PlanningRefused::OverBudget { need, .. }) => return refused(need),
        Err(_) => return Report { outcome: Outcome::DeferredPlanning, taken: Taken::default(), estimate: u64::MAX, heap_peak: scope.peak() as u64 },
    }
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let entries = crate::page::manifest::read_manifest(index, &meta).segments;
    let members = positions_of(&entries, chain_ids);
    if !stale_exclusions {
        if let Some(&i) = members.iter().find(|&&i| entries[i].exclusion.is_some()) {
            pgrx::error!("test_merge_run: segment {} has an exclusion, and the inserter merges no such input", entries[i].chain.chain_id);
        }
    }
    let mut stats = PlanStats::default();
    let mut ex = Examiner::new(index, meta.incarnation, budget, (K_READ + K_PLAN).saturating_mul(e), 0, u64::MAX / 4, crate::diag::engine_interrupt, entries.len(), &mut stats);
    let held = match held_members(&mut ex, &entries, &members, "test_merge_run") {
        Ok(h) => h,
        Err(need) => return refused(need),
    };
    let metadata = held.iter().map(|h| h.metadata).fold(0u64, u64::saturating_add);
    let others = ex.others(&members);
    let inputs: Vec<MergeInput> = members.iter().map(|&i| MergeInput { exclusion: if stale_exclusions { Some(u64::MAX) } else { None }, ..MergeInput::of(&entries[i]) }).collect();
    drop(entries);
    let parts: Vec<bitbm25::Part> = held.iter().map(|h| bitbm25::Part::new(h.seg.clone(), None)).collect();
    drop(held);
    let merge = bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(&desc), parts).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    if let Err(r) = Admission::new(budget, output_limit, merge.prepare_bound().unwrap_or(u64::MAX), metadata, others, inputs.clone()).check(e) {
        return refused(match r {
            Refused::OverBudget { need } => need,
            Refused::ManifestTooLarge { .. } => None,
        });
    }
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let prepared = merge.scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    let engine = prepared.estimate().unwrap_or(u64::MAX);
    #[cfg(any(test, feature = "pg_test"))]
    let (engine, metadata) = without_dropped(&prepared, engine, metadata);
    let admission = Admission::new(budget, output_limit, engine, metadata, others, inputs);
    let (outcome, taken, estimate) = match admission.check(e) {
        Err(Refused::OverBudget { need }) => (Outcome::NoRun, Taken::default(), need.unwrap_or(u64::MAX)),
        Err(Refused::ManifestTooLarge { .. }) => (Outcome::DeferredPlanning, Taken::default(), u64::MAX),
        Ok(estimate) => {
            let (o, t) = crate::insert_merge::merge_run_taken(index, Prepared { merge: prepared, scratch }, &admission, guard);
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
