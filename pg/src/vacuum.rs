//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock; `amvacuumcleanup` flushes, merges what the
//! engine's `merge_plan` says, and recycles pages. Both read the index as a VACUUM
//! (`open_for_maintenance`) and use only verified mappings (R31, `vacuum_part` and `Merger::open`):
//! a cache file missing they build themselves, so no query ever waits for an autovacuum worker's build, which
//! would cancel the worker (review round 2, I1).

use std::collections::HashMap;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache::Scope;
use crate::ids::unpack;
use crate::inject::injection_point;
use crate::page::alloc::{owner_kind, release, Claim, OwnerKind, Released};
use crate::page::chain::{read_chain, stamp_mismatch_error, write_exact, ChainWriter, Unadmitted, WriteMode};
use crate::merge::{candidates, trim, Groups, MergeGuard, Who};
use crate::page::manifest::{read_manifest, structure_lock, swap, Delta, ExclusionUpdate, MergeInput, SegmentEntry, StructureGuard};
use crate::page::meta::{new_chain_ids, read_meta, IdsTaken};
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
        let mut verified: std::collections::HashMap<MergeInput, bitbm25::Part> = before.entries.iter().map(|e| (MergeInput::of(e), crate::view::vacuum_part(&index, before.incarnation, e))).collect();
        drop(before);
        let guard = structure_lock(&index, true).expect("waited for");
        reclaim_ended(&index, &guard);
        crate::pending::flush_all(&index, &guard);
        injection_point(c"bitbm25-bulkdelete-after-flush");

        let view = crate::view::open_for_maintenance(&index);
        let parts: Vec<bitbm25::Part> = view.entries.iter().map(|e| verified.remove(&MergeInput::of(e)).unwrap_or_else(|| crate::view::vacuum_part(&index, view.incarnation, e))).collect();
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
                let (chain, crc, claim) = write_exact(&index, Kind::Exclusion, &bytes);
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
        {
            let guard = structure_lock(&index, true).expect("waited for");
            reclaim_ended(&index, &guard);
            crate::pending::flush_all(&index, &guard);
        }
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

/// Merges the groups `merge_plan` names, as far as this VACUUM can afford. Each merge runs without
/// the structure lock (only this VACUUM changes exclusions, and flushes only add segments, so its
/// inputs can't change under it) and is published with a swap that replaces exactly its inputs.
///
/// Segments with no row left are dropped first, all in one swap: none of their contents is read,
/// only their exclusions' pages, to free them. A merge runs only when what it needs fits the budget (`Merger::merge`), which often only a sizing
/// pass can show, so a run of many segments can't have each of its parts tried. Which parts are,
/// `MergeSearch` decides, within an allowance: its refused sizing passes read less than twice the
/// bytes of the first plan's runs. (Each input is checksummed once besides, and a merge refused
/// only once its output's length is known was assembled too.) A run that VACUUM searches ends
/// unmerged only when its smallest legal part was refused, one for all of that size. After a merge
/// the plan is made again; a run of a later plan that the allowance no longer covers is left to the
/// next VACUUM. So where a merge didn't fit, this VACUUM can leave one that does. The next goes on
/// if this one merged something of the run, and otherwise tries the same again: then only more
/// maintenance_work_mem helps.
///
/// Once no plan merges anything, each segment whose excluded share is past `dead_percent_threshold`
/// is rewritten alone if that fits, whatever run holds it: one try each, which waits for no other.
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
/// mappings, each verified once (`Merger::open`). Without `partition_by` only the members of a part
/// VACUUM tries are, just before it, so a cleanup with nothing to merge checksums nothing; with it
/// every segment is, for its bounds.
fn merge_all(index: &PgRelation) {
    let _merging = take_merge_lock(index);
    let o = crate::options::from_relation(index);
    let threshold = o.dead_percent_threshold;
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let mut merger = Merger { index, budget: budget(), files: HashMap::new() };
    let mut search = bitbm25::MergeSearch::default();
    let mut grouped = HashMap::new();
    loop {
        let mut view = crate::view::open_for_maintenance(index);
        let dead: Vec<MergeInput> = view.entries.iter().filter(|e| e.excluded == e.rows).map(MergeInput::of).collect();
        if !dead.is_empty() && publish_merge(index, dead, None, || true) {
            std::sync::Arc::make_mut(&mut view.entries).retain(|e| e.excluded < e.rows);
        }
        let target = match (&view.desc.ranges, o.target_segment_count) {
            (None, Some(t)) => usize::try_from(t).expect("a u32 fits usize"),
            _ => 0,
        };
        let groups = merge_groups(&mut merger, &view, &mut grouped);
        let mut count = view.entries.len();
        let mut merged = false;
        for r in candidates(&view.entries, &groups, cap, threshold, target, Who::Vacuum, || false).expect("asked never to stop") {
            // keep `target` segments: VACUUM trims each run at its own count, which its merges lower
            let Ok(members) = trim(&r.members, r.live, count, target) else { continue };
            let entries: Vec<&SegmentEntry> = members.iter().map(|&i| &view.entries[i]).collect();
            let run: Vec<_> = entries.iter().map(|e| bitbm25::RunMember { id: e.chain.chain_id, bytes: e.chain.bytes, live: e.rows - e.excluded }).collect();
            let group = grouped.get(&run[0].id).copied().flatten();
            let may_fit = merger.may_fit(&view, &entries);
            if let Some(removed) = search.run(group, &run, may_fit, |part| merger.merge(&view, &members[part])) {
                count -= removed;
                merged = true;
            }
        }
        if !merged {
            for (i, e) in view.entries.iter().enumerate().filter(|(_, e)| e.excluded as f64 > threshold * e.rows as f64) {
                let may_fit = merger.may_fit(&view, &[e]);
                merged |= may_fit(0..1) && search.rewrite(e.chain.chain_id, || merger.merge(&view, &[i]));
            }
        }
        if !merged {
            return;
        }
        search.plan_again();
    }
}

/// What a VACUUM's merges share: their budget, and the cache files they have opened.
struct Merger<'a> {
    index: &'a PgRelation,
    budget: u64,
    /// By chain id, a file mapped, and whether its bytes were found to be its segment's. A mapping
    /// takes no heap, so it is kept when the segment opened from it is dropped (the header's
    /// structures and the exclusion, which do), until its segment is merged. So opening it again
    /// needs no second checksum: it is the mapping whose bytes were checked, whatever became of
    /// the file's name since, and no cache file is ever written in place. A mapping this backend had
    /// verified before is taken as it is (`take_slots`). VACUUM leaves none verified for the next
    /// one in its session, which checksums what it opens again: a slot holds the header's
    /// structures too, and those of every segment can be past the budget.
    files: HashMap<u64, (crate::cache::Bytes, bool)>,
}

/// Whether a merge that needs `engine` bytes of the engine fits `budget`, beside what its inputs
/// hold and its output's page list, at a manifest of `manifest` bytes: the inserter's rule (R14).
fn fits(budget: u64, manifest: u64, held: u64, engine: u64, output: u64) -> bool {
    crate::merge::am_bytes(held, 0, manifest, output).and_then(|am| am.checked_add(engine)).is_some_and(|need| crate::merge::admits(need, budget))
}

/// The bytes entry `e`'s exclusion holds once read (its bits, in their `Arc`), and at most while it
/// is read: its chain's bytes, in a buffer that doubles as they come (`chain::grow`: the old one
/// and the new), then those beside the bits.
fn exclusion_bytes(e: &SegmentEntry) -> (u64, u64) {
    e.exclusion.map_or((0, 0), |c| (16 + 8 * e.rows.div_ceil(64), c.bytes.saturating_mul(2)))
}

impl Merger<'_> {
    /// Whether the merge of a part of `entries`, a run, may fit, going by the manifest alone: not
    /// if the schema and its exclusions don't beside the engine's floor for its rows
    /// (`Merge::rows_floor`, which is more than reading any one of them takes).
    fn may_fit(&self, view: &crate::view::View, entries: &[&SegmentEntry]) -> impl Fn(std::ops::Range<usize>) -> bool {
        let (budget, manifest) = (self.budget, read_meta(self.index).manifest.bytes);
        let (fields, schema) = (view.desc.field_count(), view.desc.engine_schema_bytes());
        // the rows, live rows and exclusions' bits of the first i members
        let mut sums = vec![(0u64, 0u64, 0u64)];
        for e in entries {
            let &(rows, live, bits) = sums.last().expect("pushed above");
            sums.push((rows + e.rows, live + e.rows - e.excluded, bits + exclusion_bytes(e).0));
        }
        move |part| {
            let (a, b) = (sums[part.start], sums[part.end]);
            fits(budget, manifest, schema + b.2 - a.2, bitbm25::Merge::rows_floor(fields, b.0 - a.0, b.1 - a.1), 0)
        }
    }

    /// Drops what the backend's caches hold of the index's segments, which no merge is charged for,
    /// keeping the mappings already verified (R31's slots).
    fn take_slots(&mut self, view: &crate::view::View) {
        for e in view.entries.iter() {
            let slot = crate::view::slot_segment(self.index, view.incarnation, e.chain.chain_id);
            if let Some(bytes) = slot.filter(|(_, verified, _)| *verified).and_then(|(segment, ..)| segment.mapped()) {
                self.files.entry(e.chain.chain_id).or_insert((bytes, true));
            }
        }
        crate::view::prune_slots_at(self.index, view.incarnation, &[]);
    }

    /// Entry `e`'s segment, its bytes verified (R31), if `admits` what opening its header takes:
    /// asked before anything is built from it. A file missing or damaged is built from the pages.
    fn open(&mut self, view: &crate::view::View, e: &SegmentEntry, admits: impl Fn(u64) -> bool) -> Option<bitbm25::Segment> {
        for _ in 0..2 {
            let build = || crate::cache::map_or_build(self.index, view.incarnation, read_meta(self.index).blocks, e);
            let (bytes, verified) = self.files.entry(e.chain.chain_id).or_insert_with(build);
            let b: &[u8] = (**bytes).as_ref();
            let header = bitbm25::Segment::metadata_bytes(b).ok().filter(|_| b.len() as u64 == e.chain.bytes);
            if header.is_some_and(|h| !admits(h)) {
                return None;
            }
            let segment = header.and_then(|_| bitbm25::Segment::from_bytes(bytes.clone()).ok());
            // (None: the checksum was stopped, and nothing unchecked is ever used: F7)
            let same = |s: &bitbm25::Segment| crate::cache::checksum_matches(s, e, Scope::File, &crate::diag::engine_interrupt).unwrap_or_else(|| crate::diag::canceled());
            if segment.as_ref().is_some_and(|s| *verified || same(s)) {
                *verified = true;
                return segment;
            }
            self.files.remove(&e.chain.chain_id);
            crate::cache::remove_damaged(self.index, view.incarnation, e);
        }
        crate::diag::raise_io(&format!("verify the cache file of segment {}", e.chain.chain_id), std::io::Error::new(std::io::ErrorKind::InvalidData, "its bytes differ from the segment's after a rebuild"))
    }

    /// Merges the entries `members` of `view` into one segment and publishes it, if what that needs
    /// fits the budget: assembled under scratch by the prepared merge, then copied into claimed
    /// pages and a draft of its cache file (`cache::Draft`). It runs under the index's current
    /// descriptor, so it ORs its inputs' impurity and records the current schema identity.
    ///
    /// Admitted with the inserter's rule (R14; Task 10 fix 5, E2), in steps (`fits`, at the
    /// manifest's size then), the first four before it takes a chain id or claims a page:
    /// 1. each input's header, and its exclusion as it is read, beside the inputs open before it and
    ///    the engine schema (`engine_schema_bytes`; built once for a descriptor, and kept by the
    ///    backend). What the backend's caches hold of the index's segments is dropped first, and
    ///    VACUUM puts nothing there: what is held is what is charged (A3);
    /// 2. the sizing pass's own state (E13), and the floor of the engine's estimate, which the
    ///    inputs' metadata gives;
    /// 3. the estimate (E1 to E12), by a sizing pass that stops as soon as what it has found is
    ///    past the budget. It sizes the output from the index's current fields and columns, so a
    ///    schema widened since the inputs were built is charged;
    /// 4. the output's page list (A5), at the assembled segment's exact length;
    /// 5. all of it again at the manifest's size as it grows: before each claim of pages for the
    ///    output, which decodes the manifest, and under the structure lock, before the swap does.
    ///
    /// The inserter's bound on the manifest's size (`INSERT_MANIFEST_BYTES`) is not VACUUM's.
    ///
    /// A refusal says whether its sizing pass read the inputs, and like a merge, how many bytes of
    /// segments like these would fit, 1/16 kept back. One refused at 4 or 5 was assembled as well,
    /// which the search's allowance doesn't count. That takes a budget that ends within the output's
    /// page list (12 bytes for 8 kB of it) or what the manifest grew by since. At 5 its pages go
    /// back at once (`give_back`).
    fn merge(&mut self, view: &crate::view::View, members: &[usize]) -> bitbm25::Tried {
        use bitbm25::Tried::{Merged, Refused};
        pgrx::check_for_interrupts();
        let (index, budget) = (self.index, self.budget);
        let fits = |held: u64, engine: u64, output: u64| fits(budget, read_meta(index).manifest.bytes, held, engine, output);
        let inputs: Vec<&SegmentEntry> = members.iter().map(|&i| &view.entries[i]).collect();
        let bytes = inputs.iter().map(|e| e.chain.bytes).sum::<u64>();
        let bound = Refused { read: false, fits: bytes / 2 };
        self.take_slots(view);
        let (mut parts, mut held) = (Vec::with_capacity(inputs.len()), view.desc.engine_schema_bytes());
        for e in &inputs {
            let (bits, reading) = exclusion_bytes(e);
            let Some(segment) = self.open(view, e, |header| fits(held.saturating_add(header).saturating_add(reading), 0, 0)) else { return bound };
            held = held.saturating_add(segment.held_metadata_bytes().unwrap_or(0) + bits);
            let exclusion = e.exclusion.map(|c| {
                let read = read_chain(index, &c, Kind::Exclusion, read_meta(index).blocks).unwrap_or_else(|err| stamp_mismatch_error(err));
                segment.exclusion_from_bytes(read.as_ref()).unwrap_or_else(raise)
            });
            parts.push(bitbm25::Part::new(segment, exclusion));
        }
        let merge = bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(&view.desc), parts).unwrap_or_else(raise);
        if !fits(held, merge.prepare_bound().unwrap_or(u64::MAX), 0) {
            return bound;
        }
        // the most engine bytes that fit before the output is known
        let am = crate::merge::am_bytes(held, 0, read_meta(index).manifest.bytes, 0).unwrap_or(u64::MAX);
        let limit = budget.saturating_sub(crate::merge::FIXED_BYTES).saturating_sub(am);
        let like = |need: u64| (bytes as f64 * limit as f64 / need as f64 * 15.0 / 16.0) as u64;
        // SAFETY: the index's catalog row.
        let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
        let prepared = match merge.scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).prepare_within(limit).unwrap_or_else(raise) {
            bitbm25::Sized::Prepared(p) => p,
            bitbm25::Sized::Over { predicted, read, .. } => return Refused { read, fits: like(predicted) },
        };
        let estimate = prepared.estimate().unwrap_or(u64::MAX);
        let refused = Refused { read: true, fits: like(estimate) };
        if !fits(held, estimate, 0) {
            return refused;
        }
        let assembled = prepared.assemble().unwrap_or_else(raise);
        let output = assembled.len();
        if !fits(held, estimate, output) {
            return refused;
        }
        let (ids, taken) = new_chain_ids(index, 1);
        let id = ids.start;
        let mut tee = crate::cache::Draft::stream(index);
        let admit = |manifest: u64| self::fits(budget, manifest, held, estimate, output);
        let mut w = ChainWriter::new(index, Kind::Segment, id, WriteMode::Shared).admitting(&admit);
        let copied = assembled.copy_to(&mut crate::cache::Teed(&mut w, &mut tee), &crate::diag::engine_interrupt);
        if copied.as_ref().is_err_and(Unadmitted::is) {
            give_back(index, &w.abandon(), id);
            return refused;
        }
        copied.unwrap_or_else(raise);
        let (chain, crc, claims) = match w.finish() {
            Err(e) if Unadmitted::is(&e) => {
                give_back(index, &[], id);
                return refused;
            }
            r => r.unwrap_or_else(raise),
        };
        injection_point(c"bitbm25-merge-after-write");
        let info = assembled.info();
        let entry = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
        drop(assembled); // its scratch files, and the inputs' heap
        if !publish_merge(index, inputs.iter().map(|e| MergeInput::of(e)).collect(), Some(Output { entry, claims, draft: tee, taken }), || fits(held, estimate, output)) {
            return refused;
        }
        for e in inputs {
            self.files.remove(&e.chain.chain_id);
        }
        Merged { fits: like(estimate) }
    }
}

/// A merge's output, written and not yet published: its entry, the claims of its pages, the draft of
/// its cache file, and the update that took its chain id.
struct Output {
    entry: SegmentEntry,
    claims: Vec<Claim>,
    draft: crate::cache::Draft,
    taken: IdsTaken,
}

/// Publishes one merge: its file finished and synced, and the WAL of its chain id flushed, before
/// the structure lock; renamed into place under it, just before a swap that replaces exactly
/// `inputs` with `output` (None: they had no row left, so there is no file, and no WAL to flush for
/// one). False if the swap refused it (R8, I13: an input changed; its claims went back unused, the
/// file goes with `installed`, and the inputs wait for the next VACUUM), or if under the lock it is
/// no longer `admitted`: flushes may have grown the manifest, which the swap decodes, since the last
/// check, and hold still now. That merge's claims go back once the lock is released (`give_back`).
fn publish_merge(index: &PgRelation, inputs: Vec<MergeInput>, output: Option<Output>, admitted: impl FnOnce() -> bool) -> bool {
    let (output, claims, file) = match output {
        Some(o) => (Some(o.entry), o.claims, Some((o.draft.finish(index), crate::cache::flush_wal(index, o.taken)))),
        None => (None, Vec::new(), None),
    };
    let output_id = output.as_ref().map(|o| o.chain.chain_id);
    injection_point(c"bitbm25-merge-before-swap");
    injection_point(c"bitbm25-vacuum-merge-before-swap");
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_LOCK.take() {
        f();
    }
    {
        let guard = structure_lock(index, true).expect("waited for");
        injection_point(c"bitbm25-merge-locked");
        if !admitted() {
            drop(guard);
            give_back(index, &claims, output_id.unwrap_or_default());
            return false;
        }
        // so no query builds it
        let installed = output.as_ref().zip(file).map(|(e, (draft, wal))| crate::cache::install(&guard, &wal, [(e, draft)]));
        injection_point(c"bitbm25-merge-installed");
        if swap(index, Delta::ReplaceSegments { inputs, output, claims }).refused {
            drop(installed);
            drop(guard);
            pgrx::log!("{}", refused_line(&index.name(), output_id));
            return false;
        }
        if let Some(i) = installed {
            i.published();
        }
    }
    injection_point(c"bitbm25-merge-after-swap");
    true
}

/// Gives back what was claimed for `output`, a merge refused after it was assembled because the
/// manifest had grown, and logs it: exactly those pages, for the next swap that publishes (this
/// cleanup's last frees them). They can't wait for `ReclaimInFlight`: outside parallel mode they are
/// this transaction's, which it takes for a running writer's. When the metapage has no room for the
/// move they do wait, and the next VACUUM frees them.
fn give_back(index: &PgRelation, claims: &[Claim], output: u64) {
    let pages = claims.iter().map(|c| c.pages.len()).sum::<usize>();
    let back = match release(index, claims) {
        Released::Released => "given back",
        Released::Deferred => "left to the next VACUUM",
    };
    pgrx::log!("bitbm25 index {}: a finished merge no longer fits the memory it may use, since the manifest grew; its inputs stay output={output}, {pages} pages claimed for it {back}", index.name());
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run once by the next merge just before it takes the structure lock.
    pub(crate) static BEFORE_LOCK: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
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
/// segment whose bounds tell no group alone, as is one whose header alone passes the budget, since
/// no merge of it fits. `grouped` keeps each segment's group for the VACUUM, so its bounds are read
/// once, and nothing of the segment stays open.
fn merge_groups(merger: &mut Merger, view: &crate::view::View, grouped: &mut HashMap<u64, Option<crate::descriptor::Group>>) -> Groups {
    let Some(r) = &view.desc.ranges else { return Groups::all(view.entries.len()) };
    let cols = view.desc.key_columns();
    let mut groups: std::collections::BTreeMap<crate::descriptor::Group, Vec<usize>> = std::collections::BTreeMap::new();
    let mut alone = Vec::new();
    merger.take_slots(view);
    for (i, e) in view.entries.iter().enumerate() {
        let group = grouped.entry(e.chain.chain_id).or_insert_with(|| {
            let (budget, manifest) = (merger.budget, read_meta(merger.index).manifest.bytes);
            let segment = merger.open(view, e, |header| fits(budget, manifest, header, 0, 0))?;
            // (borrowed from the mapping: a key can be larger than the budget)
            let bounds: Vec<bitbm25::ColumnBoundsRef> = cols.iter().map(|&c| segment.column_bounds_in_place(c as u16, &crate::diag::engine_interrupt).unwrap_or_else(raise)).collect();
            r.group_in_place(&bounds)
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
