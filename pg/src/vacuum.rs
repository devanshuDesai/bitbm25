//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock; `amvacuumcleanup` flushes, merges what the
//! engine's `merge_plan` says, and recycles pages. Both read the index as a VACUUM
//! (`open_for_maintenance`) and use only verified mappings (R31, `vacuum_part`): a cache file
//! missing they build themselves, so no query ever waits for an autovacuum worker's build, which
//! would cancel the worker (review round 2, I1).

use std::collections::HashMap;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache::Scope;
use crate::ids::unpack;
use crate::inject::injection_point;
use crate::page::alloc::{owner_kind, OwnerKind};
use crate::page::chain::{write_exact, ChainWriter, WriteMode};
use crate::merge::{candidates, trim, Groups, MergeGuard, Who};
use crate::page::manifest::{read_manifest, structure_lock, swap, Delta, ExclusionUpdate, MergeInput, SegmentEntry, StructureGuard};
use crate::page::meta::{new_chain_id, read_meta};
use crate::page::stamp::Kind;

/// `ambulkdelete`: asks `callback` about every row the index holds that isn't excluded yet, and
/// excludes those it says are dead. Under the merge lock:
/// 1. verifies what the exclusion reads of each segment's mapping, its header and ids (R31,
///    `Scope::Exclude`), before the structure lock: with the merge lock held no entry or exclusion
///    changes (a flush only adds segments), so the structure lock's hold pays only for the
///    segments its own flush adds (F6);
/// 2. under the structure lock, frees the claims of writers that ended (`reclaim_ended`), then
///    flushes the pending list, so every row is in a segment, and verifies what the flush added
///    (an entry whose exclusion changed meanwhile, which only a bypassed merge lock allows, is
///    verified again);
/// 3. has the engine extend each segment's exclusion (rows already excluded stay so, which makes
///    the several rounds of one VACUUM idempotent);
/// 4. writes the exclusions that grew as new chains and publishes them in one swap.
///
/// A callback that never says dead (the validation pass of CREATE INDEX CONCURRENTLY, which
/// collects every TID) publishes nothing.
pub(crate) unsafe fn bulk_delete(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments, passed on; the index is open and locked for VACUUM.
    unsafe {
        #[cfg(feature = "measure")]
        crate::scratch_server::scratch_server_attach();
        #[cfg(feature = "measure")]
        let traced = PgRelation::from_pg((*info).index);
        #[cfg(feature = "measure")]
        crate::maintenance::begin(&traced, crate::maintenance::Callback::BulkDelete);
        let out = excluded(info, stats, callback, state);
        #[cfg(feature = "measure")]
        crate::maintenance::finish(&traced, crate::maintenance::Callback::BulkDelete, out);
        out
    }
}

/// `bulk_delete`'s work.
unsafe fn excluded(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    #[cfg(feature = "measure")]
    let _who = crate::measure::Claimant::Vacuum.enter();
    // SAFETY: Postgres's arguments: the index open and locked for VACUUM, and its callback.
    unsafe {
        let index = PgRelation::from_pg((*info).index);
        let callback = callback.expect("ambulkdelete has a callback");
        // the merge lock first, waited for (R6): no merge replaces a segment under this delete
        let _merging = take_merge_lock(&index);
        // exclusions are built only over mappings proved to hold the bytes an exclusion reads of
        // their segments (R31), verified before the structure lock: under the merge lock they
        // stay the index's
        let before = crate::view::open_for_maintenance(&index);
        let mut verified: std::collections::HashMap<MergeInput, bitbm25::Part> = before.entries.iter().map(|e| (MergeInput::of(e), crate::view::vacuum_part(&index, before.incarnation, e, Scope::Exclude))).collect();
        drop(before);
        let guard = structure_lock(&index, true).expect("waited for");
        reclaim_ended(&index, &guard);
        let dirs = crate::pending::flush_all(&index, &guard);
        injection_point(c"bitbm25-bulkdelete-after-flush");

        let view = crate::view::open_for_maintenance(&index);
        let parts: Vec<bitbm25::Part> = view.entries.iter().map(|e| verified.remove(&MergeInput::of(e)).unwrap_or_else(|| crate::view::vacuum_part(&index, view.incarnation, e, Scope::Exclude))).collect();
        drop(verified);
        let (mut grown, mut claims, mut live, mut removed) = (Vec::new(), Vec::new(), 0u64, 0u64);
        for (entry, part) in view.entries.iter().zip(&parts) {
            let mut asked = 0u32;
            let dead = |id: u64| {
                asked += 1;
                if asked % 4096 == 0 {
                    pgrx::check_for_interrupts();
                }
                let mut tid = unpack(id);
                // the callback may raise an error (validation's sort can): let pgrx carry it
                pg_sys::ffi::pg_guard_ffi_boundary(|| callback(&mut tid, state))
            };
            let ex = part.segment.exclude(part.exclusion.as_ref(), dead).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
            if ex.excluded() > entry.excluded {
                let mut bytes = Vec::new();
                ex.write_to(&mut bytes).expect("writing to memory");
                let (chain, crc, claim) = write_exact(&index, Kind::Exclusion, &bytes, || ());
                grown.push(ExclusionUpdate { segment: entry.chain.chain_id, replaces: entry.exclusion.map(|c| c.chain_id), chain, excluded: ex.excluded(), crc });
                claims.push(claim);
                removed += ex.excluded() - entry.excluded;
            }
            live += entry.rows - ex.excluded();
        }
        injection_point(c"bitbm25-bulkdelete-before-swap");
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        let guard = if crate::mutations::TEST_UNLOCK_BEFORE_EXCLUSION_SWAP.get() {
            crate::mutations::mark("bitbm25-mutation:test_unlock_before_exclusion_swap");
            drop(guard);
            injection_point(c"bitbm25-bulkdelete-unlocked");
            structure_lock(&index, true).expect("waited for")
        } else {
            guard
        };
        if !grown.is_empty() && swap(&index, Delta::ReplaceExclusions { exclusions: grown, claims }).refused {
            drop(guard);
            crate::diag::Diag::new("exclusions-refused", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25 index {}: the exclusions of this bulk delete were refused: a segment or its exclusion changed while they were written", index.name()))
                .hint("Run VACUUM again; nothing was published.")
                .raise();
        }
        drop(guard);
        dirs.sync();

        let stats = if stats.is_null() { pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>()).cast() } else { stats };
        (*stats).num_pages = pg_sys::RelationGetNumberOfBlocksInFork(index.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
        (*stats).estimated_count = false;
        (*stats).num_index_tuples = live as f64;
        (*stats).tuples_removed += removed as f64;
        stats
    }
}

/// `amvacuumcleanup`: every VACUUM that doesn't skip index cleanup ends here (nothing for ANALYZE
/// alone). It frees what writers that ended had claimed (`reclaim_ended`), flushes the pending
/// list, merges, then moves retired chains past their horizon to the free list (deleting their
/// segments' cache files) and frees what writers that ended meanwhile had claimed.
pub(crate) unsafe fn cleanup(info: *mut pg_sys::IndexVacuumInfo, stats: *mut pg_sys::IndexBulkDeleteResult) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments, passed on; the index is open and locked for VACUUM.
    unsafe {
        // ANALYZE alone does no maintenance, so it is no operation
        if (*info).analyze_only {
            return stats;
        }
        #[cfg(feature = "measure")]
        crate::scratch_server::scratch_server_attach();
        #[cfg(feature = "measure")]
        let traced = PgRelation::from_pg((*info).index);
        #[cfg(feature = "measure")]
        crate::maintenance::begin(&traced, crate::maintenance::Callback::Cleanup);
        let out = cleaned(info, stats);
        #[cfg(feature = "measure")]
        crate::maintenance::finish(&traced, crate::maintenance::Callback::Cleanup, out);
        out
    }
}

/// `cleanup`'s work.
unsafe fn cleaned(info: *mut pg_sys::IndexVacuumInfo, stats: *mut pg_sys::IndexBulkDeleteResult) -> *mut pg_sys::IndexBulkDeleteResult {
    #[cfg(feature = "measure")]
    let _who = crate::measure::Claimant::Vacuum.enter();
    // SAFETY: Postgres's arguments: the index open and locked for VACUUM.
    unsafe {
        let index = PgRelation::from_pg((*info).index);
        let dirs = {
            let guard = structure_lock(&index, true).expect("waited for");
            reclaim_ended(&index, &guard);
            crate::pending::flush_all(&index, &guard)
        };
        dirs.sync();
        injection_point(c"bitbm25-cleanup-before-merge");
        merge_all(&index);
        let meta = {
            let _guard = structure_lock(&index, true).expect("waited for");
            let incarnation = read_meta(&index).incarnation;
            for r in swap(&index, Delta::Recycle).recycled {
                if let Some((chain_id, crc)) = r.cache {
                    crate::cache::remove(&index, incarnation, chain_id, crc);
                }
            }
            swap(&index, Delta::ReclaimInFlight);
            read_meta(&index)
        };
        let m = read_manifest(&index, &meta);
        let stats = if stats.is_null() { pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>()).cast() } else { stats };
        (*stats).num_pages = pg_sys::RelationGetNumberOfBlocksInFork(index.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
        (*stats).estimated_count = false;
        (*stats).num_index_tuples = (m.segments.iter().map(|s| s.rows - s.excluded).sum::<u64>() + meta.pending.rows) as f64;
        (*stats).pages_free = m.free.len() as u32;
        stats
    }
}

/// Frees the claims of writers that ended without publishing (`Delta::ReclaimInFlight`), if the
/// metapage holds any, before this VACUUM claims a page of its own (Task 10 fix 5, E1). Only
/// VACUUM frees them, and its flush, exclusions and merges claim with the metapage's reserve
/// kept, so a metapage they crowd past it would refuse VACUUM itself and stay crowded. A running
/// writer's claim stays (`owner_kind`). The caller holds the structure lock and has claimed
/// nothing in this callback yet, so a claim under `VACUUM_OWNER` is a dead VACUUM's.
fn reclaim_ended(index: &PgRelation, _guard: &StructureGuard) {
    // SAFETY: a plain read of transaction state.
    let me = unsafe { pg_sys::GetTopTransactionIdIfAny() };
    if read_meta(index).in_flight.iter().any(|c| owner_kind(c.owner, me) == OwnerKind::Ended) {
        swap(index, Delta::ReclaimInFlight);
    }
}

/// The merge lock, waited for (R6), unless a test build's `bitbm25.test_skip_merge_lock` bypasses it.
fn take_merge_lock(index: &PgRelation) -> Option<MergeGuard<'_>> {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_SKIP_MERGE_LOCK.get() {
        crate::mutations::mark("bitbm25-mutation:test_skip_merge_lock");
        return None;
    }
    // R30's negative control: a package that keeps this branch and its marker, exporting nothing
    // (t/054 must fail on it, naming the marker)
    #[cfg(all(feature = "negative_control", not(any(test, feature = "pg_test", feature = "injection_points"))))]
    if std::hint::black_box(false) {
        std::hint::black_box("bitbm25-mutation:test_skip_merge_lock");
        return None;
    }
    crate::merge::merge_lock(index, true)
}

/// The memory a VACUUM's merge may use: `maintenance_work_mem`, or `autovacuum_work_mem` in an
/// autovacuum worker when it is set.
fn budget() -> u64 {
    // SAFETY: plain reads of GUCs and of this process's kind.
    let kb = unsafe {
        if pg_sys::MyBackendType == pg_sys::BackendType::B_AUTOVAC_WORKER && pg_sys::autovacuum_work_mem != -1 {
            pg_sys::autovacuum_work_mem
        } else {
            pg_sys::maintenance_work_mem
        }
    };
    (kb.max(0) as u64).saturating_mul(1024)
}

/// Merges the groups `merge_plan` names until it names none this VACUUM can afford. Each merge
/// runs without the structure lock (only this VACUUM changes exclusions, and flushes only add
/// segments, so its inputs can't change under it) and is published with a swap that replaces
/// exactly its inputs.
///
/// Segments with no row left are dropped first, all in one swap, and nothing of them is read
/// (Task 10 fix 7). A run whose merge doesn't fit the budget is merged in parts that do
/// (`merge_run`). Once no run merges any further, each segment left whose excluded share is past
/// `dead_percent_threshold` is rewritten alone if that fits, whatever run holds it.
///
/// The maintenance options (spec §9): under `max_merged_segment_size` a group of several segments
/// is merged in runs of consecutive members whose bytes fit it, a run of one left as it is (ruling
/// R27; a rewrite of one segment, which only drops rows, runs whatever its size); with
/// `target_segment_count` a run whose merge would leave fewer segments than that merges only its
/// newest members, as many as leave exactly that many (R26: merging stops at the target rather
/// than at nothing, so flushed segments can't pile up).
///
/// With `partition_by` (execution-scale spec §5) the plan is made for each merge group apart
/// (`merge_groups`), so no merge spans two of them, and `target_segment_count` (the range count)
/// stops no merge: a group's segments merge as they would alone.
///
/// R31 (F6): merge inputs, and with `partition_by` the grouping bounds, are read from verified
/// mappings. Without `partition_by` only the members of a part VACUUM sizes are verified, just
/// before it, so a cleanup with nothing to merge checksums nothing; with it every segment is, for
/// its bounds.
fn merge_all(index: &PgRelation) {
    let _merging = take_merge_lock(index);
    let o = crate::options::from_relation(index);
    let threshold = o.dead_percent_threshold;
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let mut tries = Tries { budget: budget(), most: u64::MAX, refused: HashMap::new() };
    let mut grouped = HashMap::new();
    loop {
        let mut view = crate::view::open_for_maintenance(index);
        let dead: Vec<MergeInput> = view.entries.iter().filter(|e| e.excluded == e.rows).map(MergeInput::of).collect();
        if !dead.is_empty() {
            publish_merge(index, dead, None, Vec::new(), None);
            view.entries.retain(|e| e.excluded < e.rows);
        }
        let target = match (&view.desc.ranges, o.target_segment_count) {
            (None, Some(t)) => usize::try_from(t).expect("a u32 fits usize"),
            _ => 0,
        };
        let mut count = view.entries.len();
        let mut merged = false;
        for run in candidates(&view.entries, &merge_groups(index, &view, &mut grouped), cap, threshold, target, Who::Vacuum, || false).expect("asked never to stop") {
            // keep `target` segments: VACUUM trims each run at its own count, which its merges lower
            let Ok(members) = trim(&run.members, run.live, count, target) else { continue };
            if let Some(removed) = merge_run(index, &view, members, &mut tries) {
                count -= removed;
                merged = true;
            }
        }
        if !merged {
            for (i, _) in view.entries.iter().enumerate().filter(|(_, e)| e.excluded as f64 > threshold * e.rows as f64) {
                merged |= merge_part(index, &view, &[i], &mut tries);
            }
        }
        if !merged {
            return;
        }
    }
}

/// What a VACUUM's merges are admitted against, and what its sizing passes have shown.
struct Tries {
    budget: u64,
    /// The most bytes of the next part to size: what the last pass predicts would fit. It chooses
    /// a part and refuses none (`merge_run`).
    most: u64,
    /// The merges refused, each with the `most` its pass left.
    refused: HashMap<Vec<MergeInput>, u64>,
}

/// Merges `members`, a run (oldest first), as far as the budget lets it, each part published
/// alone: its newest members, as many as the last pass predicts would fit, then the newest of
/// those left, and so on. `merge_all` plans again after that, so parts that came out small merge
/// further. Returns how many segments its merges removed; None: nothing merged.
///
/// A part short of the run keeps merge_plan's rule: its oldest member holds no more live rows than
/// the rest of it, so no segment is rewritten to take in newer ones a fraction of its size, and
/// each rewrite at least doubles what its oldest member held.
///
/// Which parts are sized (Task 10 fix 7). The next part is the largest of at most `Tries::most`
/// bytes, which is at most half those of a part just refused; when the rule allows none that
/// small, it is the smallest the rule allows. So a prediction only orders the tries. A refusal is
/// a proven lower bound's or the part's own sizing pass's (`merge_part`; `Merge::rows_floor`
/// before its files are opened), and that pass stops at the budget. A run that merges nothing
/// then holds no part that fits, but one that holds a refused part, and an estimate grows with its
/// inputs (to within a few bytes: merge_memory's estimate_grows_with_inputs).
fn merge_run(index: &PgRelation, view: &crate::view::View, members: &[usize], tries: &mut Tries) -> Option<usize> {
    let (n, budget) = (members.len(), tries.budget);
    let fields = view.desc.engine_schema().fields.len();
    // the bytes, rows and live rows of the first i members
    let mut sums = vec![(0u64, 0u64, 0u64)];
    for &i in members {
        let (e, &(bytes, rows, live)) = (&view.entries[i], sums.last().expect("pushed above"));
        sums.push((bytes + e.chain.bytes, rows + e.rows, live + e.rows - e.excluded));
    }
    let bytes = |a: usize, b: usize| sums[b].0 - sums[a].0;
    let live = |a: usize, b: usize| sums[b].2 - sums[a].2;
    let may = |a: usize, b: usize| {
        ((a, b) == (0, n) || (b - a > 1 && live(a, a + 1) <= live(a + 1, b))) && crate::merge::admits(bitbm25::Merge::rows_floor(fields, sums[b].1 - sums[a].1, live(a, b)), budget)
    };
    let (mut end, mut removed) = (n, None);
    let mut over: Vec<(usize, usize)> = Vec::new();
    while end > 0 {
        pgrx::check_for_interrupts();
        // past every refused part's oldest member, so that no part holds one
        let from = over.iter().filter(|p| p.1 <= end).map(|p| p.0 + 1).max().unwrap_or(0);
        let largest = (from..end).find(|&a| bytes(a, end) <= tries.most && may(a, end)).map(|a| (a, end));
        let smallest = || (from..end).rev().find(|&a| may(a, end)).map(|a| (a, (a + 1..end).find(|&b| may(a, b)).unwrap_or(end)));
        let Some((a, b)) = largest.or_else(smallest) else {
            end -= 1;
            continue;
        };
        if merge_part(index, view, &members[a..b], tries) {
            *removed.get_or_insert(0) += b - a - 1;
            end = a;
        } else {
            over.push((a, b));
        }
    }
    removed
}

/// Merges `members` into one segment and publishes it; false if it was refused, now or earlier in
/// this VACUUM: by its admission (`merge`) or at its swap.
fn merge_part(index: &PgRelation, view: &crate::view::View, members: &[usize], tries: &mut Tries) -> bool {
    let inputs: Vec<MergeInput> = members.iter().map(|&i| MergeInput::of(&view.entries[i])).collect();
    if let Some(&most) = tries.refused.get(&inputs) {
        tries.most = most;
        return false;
    }
    let (published, share) = match merge(index, view, members, tries.budget) {
        Ok((output, claims, tee, share)) => (publish_merge(index, inputs.clone(), Some(output), claims, Some(tee)), share),
        Err(share) => (false, share),
    };
    let bytes: u64 = members.iter().map(|&i| view.entries[i].chain.bytes).sum();
    tries.most = (bytes as f64 * if published { share } else { share.min(0.5) }) as u64;
    if !published {
        tries.refused.insert(inputs, tries.most);
    }
    published
}

/// Publishes one merge: its file finished and synced, and the WAL of its chain id flushed, before
/// the structure lock; renamed into place under it, just before a swap that replaces exactly
/// `inputs` with `output` (None: they had no row left). False if the swap refused it (R8, I13: an
/// input changed; its claims went back unused, the file goes with `installed`, and the inputs
/// wait for the next VACUUM).
fn publish_merge(index: &PgRelation, inputs: Vec<MergeInput>, output: Option<SegmentEntry>, claims: Vec<crate::page::alloc::Claim>, tee: Option<crate::cache::Draft>) -> bool {
    let output_id = output.as_ref().map(|o| o.chain.chain_id);
    let draft = tee.map(|d| d.finish(index));
    let wal = crate::cache::flush_wal(index);
    injection_point(c"bitbm25-merge-before-swap");
    injection_point(c"bitbm25-vacuum-merge-before-swap");
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_LOCK.take() {
        f();
    }
    let dirs = {
        let guard = structure_lock(index, true).expect("waited for");
        injection_point(c"bitbm25-merge-locked");
        let installed = crate::cache::install(&guard, &wal, output.iter().zip(draft)); // so no query builds it
        injection_point(c"bitbm25-merge-installed");
        if swap(index, Delta::ReplaceSegments { inputs, output, claims }).refused {
            drop(installed);
            drop(guard);
            pgrx::log!("{}", refused_line(&index.name(), output_id));
            return false;
        }
        installed.published()
    };
    dirs.sync();
    injection_point(c"bitbm25-merge-after-swap");
    true
}

/// The LOG line of a merge whose swap was refused: the index, and the chain id of the output it
/// wrote (its cache file is never installed, and no file named for it stays; None: its inputs had
/// no row left).
pub(crate) fn refused_line(index: &str, output: Option<u64>) -> String {
    let output = output.map_or_else(|| "none".to_string(), |id| id.to_string());
    format!("bitbm25 index {index}: a merge's swap was refused (an input or its exclusion changed); its inputs stay output={output}")
}

/// The segments of `view` that may merge together, each set in manifest order: every segment,
/// or with `partition_by` those of one merge group (`Ranges::group`, R31: by their key columns'
/// bounds, read from the verified mappings, so a merge's output stays in its inputs' ranges), a
/// segment whose bounds tell no group alone. `grouped` keeps each segment's group for the VACUUM,
/// so its bounds are read once; what reading them opened isn't held past it.
fn merge_groups(index: &PgRelation, view: &crate::view::View, grouped: &mut HashMap<u64, Option<crate::descriptor::Group>>) -> Groups {
    let Some(r) = &view.desc.ranges else { return Groups::all(view.entries.len()) };
    let cols = view.desc.key_columns();
    let mut groups: std::collections::BTreeMap<crate::descriptor::Group, Vec<usize>> = std::collections::BTreeMap::new();
    let mut alone = Vec::new();
    for (i, e) in view.entries.iter().enumerate() {
        let group = grouped.entry(e.chain.chain_id).or_insert_with(|| {
            let part = crate::view::vacuum_part(index, view.incarnation, e, Scope::File);
            let bounds: Vec<bitbm25::ColumnBounds> = cols.iter().map(|&c| part.segment.column_bounds_with(c as u16, &crate::diag::engine_interrupt).unwrap_or_else(raise)).collect();
            crate::view::prune_slots_at(index, view.incarnation, &[]);
            r.group(&bounds)
        });
        match group {
            Some(g) => groups.entry(*g).or_default().push(i),
            None => alone.push(vec![i]),
        }
    }
    Groups { members: groups.into_values().chain(alone).collect(), barriers: Vec::new() }
}

fn raise<T>(e: std::io::Error) -> T {
    crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
}

/// The segments `members` merged into a new chain: assembled under scratch by the prepared merge,
/// then copied into claimed pages and a draft of its cache file (`cache::Draft`); Err if that
/// needs more memory than the budget (they wait, and their deleted rows with them). Both with the
/// share of the members' bytes that would fit, 1/16 kept back, going by the engine's estimate or
/// what a stopped pass predicts it at; half of them when no pass ran.
///
/// Admitted with the inserter's rule (R14; Task 10 fix 5, E2), before it takes a chain id or
/// claims a page: the engine's lower bound (E13) before the sizing pass, and its estimate
/// (E1–E12) after it, each with the access method's terms at the manifest's size then
/// (`am_bytes`, A1–A6) and FIXED_BYTES (`admits`). The pass is given the engine's share of the
/// budget (Task 10 fix 6, F1): a merge whose floor alone passes it (the inputs' rows, fields and
/// columns: `estimate_floor`) is refused before the pass, and a pass stops as soon as what it has
/// found does; the estimate would refuse either. The estimate sizes the output from the index's
/// current fields and columns, so a schema widened since the inputs were built is charged. A3 is
/// what the inputs hold: their mappings' metadata and their exclusions' bits. The backend keeps
/// every mapping and exclusion it opened, so the index's others are dropped first, and an input is
/// opened only while those before it fit (Task 10 fix 7): what is held is what is charged. A5, the
/// output's page list, is charged at the assembled segment's exact length, checked once more before
/// the copy (VACUUM has no cap to charge before). The inserter's bound on the manifest's size
/// (`INSERT_MANIFEST_BYTES`) is not VACUUM's.
///
/// The merge runs under the index's current descriptor, so it ORs its inputs' impurity and
/// records the current schema identity.
fn merge(index: &PgRelation, view: &crate::view::View, members: &[usize], budget: u64) -> Result<(SegmentEntry, Vec<crate::page::alloc::Claim>, crate::cache::Draft, f64), f64> {
    let am = |held: u64, output: u64| crate::merge::am_bytes(held, 0, read_meta(index).manifest.bytes, output);
    let fits = |held: u64, engine: u64, output: u64| am(held, output).and_then(|am| am.checked_add(engine)).is_some_and(|need| crate::merge::admits(need, budget));
    let inputs: Vec<SegmentEntry> = members.iter().map(|&i| view.entries[i].clone()).collect();
    crate::view::prune_slots_at(index, view.incarnation, &inputs);
    let (mut parts, mut held) = (Vec::with_capacity(inputs.len()), 0u64);
    for e in &inputs {
        let part = crate::view::vacuum_part(index, view.incarnation, e, Scope::File);
        let bits = part.exclusion.as_ref().map_or(0, |_| 16 + 8 * e.rows.div_ceil(64));
        held = held.saturating_add(part.segment.held_metadata_bytes().unwrap_or(0) + bits);
        if !fits(held, 0, 0) {
            return Err(0.5);
        }
        parts.push(part);
    }
    let merge = bitbm25::Merge::in_schema(std::sync::Arc::new(view.desc.engine_schema()), parts).unwrap_or_else(raise);
    if !fits(held, merge.prepare_bound().unwrap_or(u64::MAX), 0) {
        return Err(0.5);
    }
    // the most engine bytes that fit before the output is known
    let limit = budget.saturating_sub(crate::merge::FIXED_BYTES).saturating_sub(am(held, 0).unwrap_or(u64::MAX));
    let share = |need: u64| limit as f64 / need as f64 * 15.0 / 16.0;
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let prepared = match merge.scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare_within(limit).unwrap_or_else(raise) {
        bitbm25::Sized::Prepared(p) => p,
        bitbm25::Sized::Over { predicted, .. } => return Err(share(predicted)),
    };
    let estimate = prepared.estimate().unwrap_or(u64::MAX);
    let share = share(estimate);
    if !fits(held, estimate, 0) {
        return Err(share);
    }
    let assembled = prepared.assemble().unwrap_or_else(raise);
    if !fits(held, estimate, assembled.len()) {
        return Err(share);
    }
    let id = new_chain_id(index);
    let mut tee = crate::cache::Draft::stream(index);
    let mut w = ChainWriter::new(index, Kind::Segment, id, WriteMode::Shared);
    assembled.copy_to(&mut crate::cache::Teed(&mut w, &mut tee), &crate::diag::engine_interrupt).unwrap_or_else(raise);
    let (chain, crc, claims) = w.finish().unwrap_or_else(raise);
    injection_point(c"bitbm25-merge-after-write");
    let info = assembled.info();
    Ok((SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) }, claims, tee, share))
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    pub(crate) static BEFORE_LOCK: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}
