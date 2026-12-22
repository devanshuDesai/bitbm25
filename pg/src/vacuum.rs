//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock; `amvacuumcleanup` flushes, merges what the
//! engine's `merge_plan` says, and recycles pages. Both read the index as a VACUUM
//! (`open_for_maintenance`) and use only verified mappings (R31, `vacuum_part`): a cache file
//! missing they build themselves, so no query ever waits for an autovacuum worker's build, which
//! would cancel the worker (review round 2, I1).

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
/// The maintenance options (spec §9): under `max_merged_segment_size` a group of several segments
/// is merged in runs of consecutive members whose bytes fit it, a run of one left as it is (ruling
/// R27; a rewrite of one segment, which only drops rows, runs whatever its size); with
/// `target_segment_count` a run whose merge would leave fewer segments than that merges only its
/// newest members, as many as leave exactly that many (R26: merging stops at the target rather
/// than at nothing, so flushed segments can't pile up). A run with no row left is dropped.
///
/// With `partition_by` (execution-scale spec §5) the plan is made for each merge group apart
/// (`merge_groups`), so no merge spans two of them, and `target_segment_count` (the range count)
/// stops no merge: a group's segments merge as they would alone.
///
/// R31 (F6): merge inputs, and with `partition_by` the grouping bounds, are read from verified
/// mappings. Without `partition_by` only a run's members are verified, just before they merge, so
/// a cleanup with nothing to merge checksums nothing; with it every segment is, for its bounds.
///
/// A run whose merge doesn't fit the budget is merged in parts that do (`merge_in_parts`).
fn merge_all(index: &PgRelation) {
    let _merging = take_merge_lock(index);
    let o = crate::options::from_relation(index);
    let threshold = o.dead_percent_threshold;
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let mut sizer = Sizer { budget: budget(), refusals: REFUSED_SIZINGS, excess: None, guess: 0.0 };
    let mut skipped = std::collections::HashSet::new();
    loop {
        let mut view = crate::view::open_for_maintenance(index);
        if view.desc.ranges.is_some() {
            crate::view::verify_view(index, &mut view);
        }
        let target = match (&view.desc.ranges, o.target_segment_count) {
            (None, Some(t)) => usize::try_from(t).expect("a u32 fits usize"),
            _ => 0,
        };
        let mut count = view.entries.len();
        let mut merged = false;
        for run in candidates(&view.entries, &merge_groups(&view), cap, threshold, target, Who::Vacuum, || false).expect("asked never to stop") {
            // keep `target` segments: VACUUM trims each run at its own count, which its merges lower
            let Ok(members) = trim(&run.members, run.live, count, target) else { continue };
            let removed = merge_in_parts(index, &view, members, &mut sizer, &mut skipped);
            count -= removed;
            merged |= removed > 0;
        }
        if !merged {
            return;
        }
    }
}

/// The sizing passes the estimate may refuse in one VACUUM, stopped or whole (Task 10 fix 6, F2);
/// after the last, the VACUUM sizes nothing more. A pass admitted is followed by its merge, so
/// only these are work done for nothing.
const REFUSED_SIZINGS: u32 = 4;

/// The excess a part is predicted with, over the most any pass found: a part's excess per byte
/// grows a little as it shrinks (fewer inputs share its terms), and a part predicted at the edge
/// of the budget would cost a refused pass.
const MARGIN: f64 = 1.0625;

/// What a VACUUM's merges are admitted against, and what its sizing passes have shown: the
/// budget, the refused passes left, and the most engine bytes past the floor (`estimate_floor`)
/// per input byte that a whole pass found (`excess`), or before any did, that a stopped pass's
/// share of its terms extrapolates to (`guess`). That predicts a part's estimate before its
/// pass, to choose which part to size; only the estimate admits a merge.
struct Sizer {
    budget: u64,
    refusals: u32,
    excess: Option<f64>,
    guess: f64,
}

impl Sizer {
    /// Whether a merge needing `engine` of the engine fits the budget with the AM terms
    /// (`am_bytes`: its inputs' metadata and exclusions `held`, the manifest's size now, an output
    /// of `output` bytes) and FIXED_BYTES (`admits`).
    fn fits(&self, index: &PgRelation, held: u64, engine: u64, output: u64) -> bool {
        crate::merge::am_bytes(held, 0, read_meta(index).manifest.bytes, output).and_then(|am| am.checked_add(engine)).is_some_and(|need| crate::merge::admits(need, self.budget))
    }

    /// The most engine bytes that `fits` before the output is known: a sizing pass whose estimate
    /// passes it is refused.
    fn limit(&self, index: &PgRelation, held: u64) -> u64 {
        crate::merge::am_bytes(held, 0, read_meta(index).manifest.bytes, 0).map_or(0, |am| self.budget.saturating_sub(crate::merge::FIXED_BYTES).saturating_sub(am))
    }

    /// How many of the newest of `parts` (a run's members still to merge, oldest first, `bytes`
    /// each) to size next: the most, `least` at fewest, whose lower bound (E13) fits, whose floor
    /// with the excess per byte found so far (`MARGIN` over it) fits too, and that `allowed`
    /// allows. None when none are, or when no refused pass is left. Both tests grow with the
    /// members taken, so the most is searched.
    fn take(&self, index: &PgRelation, schema: &std::sync::Arc<bitbm25::Schema>, parts: &[bitbm25::Part], bytes: &[u64], least: usize, allowed: impl Fn(usize) -> bool) -> Option<usize> {
        if self.refusals == 0 {
            return None;
        }
        let n = parts.len();
        let fits = |k: usize| {
            let chunk = &parts[n - k..];
            let (merge, held) = (bitbm25::Merge::in_schema(schema.clone(), chunk.to_vec()).unwrap_or_else(raise), held(chunk));
            let per_byte = self.excess.unwrap_or(self.guess) * MARGIN;
            let predicted = merge.estimate_floor().unwrap_or(u64::MAX).saturating_add((per_byte * bytes[n - k..].iter().sum::<u64>() as f64) as u64);
            self.fits(index, held, merge.prepare_bound().unwrap_or(u64::MAX), 0) && self.fits(index, held, predicted, 0)
        };
        // the most k in least..=n that fits: fits(lo) holds, fits(hi + 1) doesn't
        if n < least || !fits(least) {
            return None;
        }
        let (mut lo, mut hi) = (least, n);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        (least..=lo).rev().find(|&k| allowed(k))
    }

    /// What a whole pass sized: an estimate `engine` over a floor `floor` for inputs of `bytes`.
    fn learn(&mut self, engine: u64, floor: u64, bytes: u64) {
        if bytes > 0 {
            let e = engine.saturating_sub(floor) as f64 / bytes as f64;
            self.excess = Some(self.excess.map_or(e, |x| x.max(e)));
        }
    }

    /// What a pass stopped at: past the floor `floor` by `bound` after `walked` of its terms, for
    /// inputs of `bytes`.
    fn stopped(&mut self, bound: u64, walked: f64, floor: u64, bytes: u64) {
        if bytes > 0 && walked > 0.0 {
            self.guess = self.guess.max(bound.saturating_sub(floor) as f64 / walked / bytes as f64);
        }
    }
}

/// The metadata a merge's inputs hold (A3): their mappings' and their exclusions' bits.
fn held(parts: &[bitbm25::Part]) -> u64 {
    parts.iter().map(|p| p.segment.held_metadata_bytes().unwrap_or(0) + p.exclusion.as_ref().map_or(0, |_| 16 + 8 * p.segment.info().rows.div_ceil(64))).fold(0u64, u64::saturating_add)
}

fn raise<T>(e: std::io::Error) -> T {
    crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
}

/// Merges `members`, a run (oldest first), as far as the budget lets it (Task 10 fix 6, F2): the
/// whole run if its merge fits; else its newest members, as many as fit, then the newest of
/// those left, and so on, each part merged and published alone. A part short of the members left
/// keeps merge_plan's rule: its oldest member holds no more live rows than the rest of it, so no
/// segment is rewritten to take in newer ones a fraction of its size, and each rewrite at least
/// doubles what its oldest member held. A member that merges with none of those before it that
/// way is left as it is, and so is a run of one member that doesn't fit. A run with no row left
/// is dropped whole, and nothing of it is read. Returns how many segments its merges removed. A
/// part refused, by the estimate or at its swap, is `skipped` for the rest of the VACUUM.
fn merge_in_parts(index: &PgRelation, view: &crate::view::View, members: &[usize], sizer: &mut Sizer, skipped: &mut std::collections::HashSet<Vec<MergeInput>>) -> usize {
    let entries = &view.entries;
    let inputs_of = |m: &[usize]| -> Vec<MergeInput> { m.iter().map(|&i| MergeInput::of(&entries[i])).collect() };
    let live_of = |m: &[usize]| -> u64 { m.iter().map(|&i| entries[i].rows - entries[i].excluded).sum() };
    if live_of(members) == 0 {
        let inputs = inputs_of(members);
        if skipped.contains(&inputs) {
            return 0;
        }
        if publish_merge(index, inputs.clone(), None, Vec::new(), None) {
            return members.len();
        }
        skipped.insert(inputs);
        return 0;
    }
    let parts: Vec<bitbm25::Part> = members.iter().map(|&i| if view.parts.is_empty() { crate::view::vacuum_part(index, view.incarnation, &entries[i], Scope::File) } else { view.parts[i].clone() }).collect();
    let bytes: Vec<u64> = members.iter().map(|&i| entries[i].chain.bytes).collect();
    let live: Vec<u64> = members.iter().map(|&i| entries[i].rows - entries[i].excluded).collect();
    let schema = std::sync::Arc::new(view.desc.engine_schema());
    let least = members.len().min(2);
    let (mut end, mut removed) = (members.len(), 0);
    while end >= least {
        let allowed = |k: usize| (k == end || live[end - k] <= live[end - k + 1..end].iter().sum::<u64>()) && !skipped.contains(&inputs_of(&members[end - k..end]));
        let Some(k) = sizer.take(index, &schema, &parts[..end], &bytes[..end], least, allowed) else {
            // its newest member merges with none before it, within the budget and the rule: left as it is
            end -= 1;
            continue;
        };
        let chunk = &members[end - k..end];
        let inputs = inputs_of(chunk);
        let merged = if live_of(chunk) == 0 { Some((None, Vec::new(), None)) } else { merge(index, &schema, parts[end - k..end].to_vec(), bytes[end - k..end].iter().sum(), sizer).map(|(e, c, t)| (Some(e), c, Some(t))) };
        let Some((output, claims, tee)) = merged else {
            skipped.insert(inputs);
            continue;
        };
        let shrink = k - usize::from(output.is_some());
        if publish_merge(index, inputs.clone(), output, claims, tee) {
            removed += shrink;
        } else {
            skipped.insert(inputs);
        }
        end -= k;
    }
    removed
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
/// wrote (its cache file is never installed, and no file named for it stays; None: the run had
/// no row left).
pub(crate) fn refused_line(index: &str, output: Option<u64>) -> String {
    let output = output.map_or_else(|| "none".to_string(), |id| id.to_string());
    format!("bitbm25 index {index}: a merge's swap was refused (an input or its exclusion changed); its inputs stay output={output}")
}

/// The segments of `view` that may merge together, each set in manifest order: every segment,
/// or with `partition_by` those of one merge group (`Ranges::group`, R31: by their key columns'
/// bounds, read from the verified mappings, so a merge's output stays in its inputs' ranges), a
/// segment whose bounds tell no group alone.
fn merge_groups(view: &crate::view::View) -> Groups {
    let Some(r) = &view.desc.ranges else { return Groups::all(view.entries.len()) };
    let cols = view.desc.key_columns();
    let mut groups: std::collections::BTreeMap<crate::descriptor::Group, Vec<usize>> = std::collections::BTreeMap::new();
    let mut alone = Vec::new();
    for (i, p) in view.parts.iter().enumerate() {
        let bounds: Vec<bitbm25::ColumnBounds> = cols.iter().map(|&c| p.segment.column_bounds_with(c as u16, &crate::diag::engine_interrupt).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other))).collect();
        match r.group(&bounds) {
            Some(g) => groups.entry(g).or_default().push(i),
            None => alone.push(vec![i]),
        }
    }
    Groups { members: groups.into_values().chain(alone).collect(), barriers: Vec::new() }
}

/// One part of a run merged into a new chain: assembled under scratch by the prepared merge, then
/// copied into claimed pages and a draft of its cache file (`cache::Draft`); None if it needs more
/// memory than the budget (the part waits, and its deleted rows with it).
///
/// Admitted with the inserter's rule (R14; Task 10 fix 5, E2), before it takes a chain id or
/// claims a page: the engine's lower bound (E13) before the sizing pass, and its estimate
/// (E1–E12) after it, each with the access method's terms at the manifest's size then
/// (`am_bytes`, A1–A6) and FIXED_BYTES (`admits`). The pass is given the engine's share of the
/// budget (`Sizer::limit`, Task 10 fix 6, F1): a merge whose floor alone passes it (the inputs'
/// rows, fields and columns: `estimate_floor`) is refused before the pass, and a pass stops as
/// soon as what it has found does; the estimate would refuse either. The estimate sizes the
/// output from the index's current fields and columns, so a schema widened since the inputs were
/// built is charged. A3 is what the inputs hold: their mappings' metadata and their exclusions'
/// bits. A5, the output's page list, is charged at the assembled segment's exact length, checked
/// once more before the copy (VACUUM has no cap to charge before). The inserter's bound on the
/// manifest's size (`INSERT_MANIFEST_BYTES`) is not VACUUM's. A pass refused, stopped or whole,
/// counts against the VACUUM's refused passes, and what each pass found past the floor is
/// learned (`Sizer`).
///
/// The merge runs under the index's current descriptor, so it ORs its inputs' impurity and
/// records the current schema identity.
fn merge(index: &PgRelation, schema: &std::sync::Arc<bitbm25::Schema>, parts: Vec<bitbm25::Part>, bytes: u64, sizer: &mut Sizer) -> Option<(SegmentEntry, Vec<crate::page::alloc::Claim>, crate::cache::Draft)> {
    let held = held(&parts);
    let merge = bitbm25::Merge::in_schema(schema.clone(), parts).unwrap_or_else(raise);
    if !sizer.fits(index, held, merge.prepare_bound().unwrap_or(u64::MAX), 0) {
        return None;
    }
    let floor = merge.estimate_floor().unwrap_or(u64::MAX);
    let limit = sizer.limit(index, held);
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let prepared = match merge.scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare_within(limit).unwrap_or_else(raise) {
        bitbm25::Sized::Prepared(p) => p,
        bitbm25::Sized::Over { bound, walked } => {
            // walked nothing: the floor refused it, with no pass
            if walked > 0.0 {
                sizer.stopped(bound, walked, floor, bytes);
                sizer.refusals -= 1;
            }
            return None;
        }
    };
    let estimate = prepared.estimate().unwrap_or(u64::MAX);
    sizer.learn(estimate, floor, bytes);
    if !sizer.fits(index, held, estimate, 0) {
        sizer.refusals -= 1;
        return None;
    }
    let assembled = prepared.assemble().unwrap_or_else(raise);
    if !sizer.fits(index, held, estimate, assembled.len()) {
        sizer.refusals -= 1;
        return None;
    }
    let id = new_chain_id(index);
    let mut tee = crate::cache::Draft::stream(index);
    let mut w = ChainWriter::new(index, Kind::Segment, id, WriteMode::Shared);
    assembled.copy_to(&mut crate::cache::Teed(&mut w, &mut tee), &crate::diag::engine_interrupt).unwrap_or_else(raise);
    let (chain, crc, claims) = w.finish().unwrap_or_else(raise);
    injection_point(c"bitbm25-merge-after-write");
    let info = assembled.info();
    Some((SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) }, claims, tee))
}
